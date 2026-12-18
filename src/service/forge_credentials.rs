//! Storing, revoking and listing forge credentials, and keeping GitHub App installations
//! bound to this scope (`forge_accounts`). The onboarding CLI's admin routes (DE 6/8) and
//! the install callback (DE 5/8) call it; it does no HTTP routing itself.
//!
//! Secrets are sealed with `AXL_SECRET_KEY` (`delivery::seal`) before they reach the store;
//! storing is refused without the key. Every write clears the resolver's caches, so the
//! next request uses what was stored.

use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;

use crate::clock::Clock;
use crate::delivery::github::app::{AppKeyError, AppSecrets, Installation, OAuthClient};
use crate::delivery::github::credentials::{CredentialError, SecretToken, TokenPurpose};
use crate::delivery::github::resolver::{Binding, CredentialResolver, FORGE};
use crate::delivery::github::verify::{RepoCheck, TokenVerifier};
use crate::delivery::seal;
use crate::http::Shutdown;
use crate::store::{
    AccountBinding, AccountStatus, CredentialPurpose, ForgeAccount, ForgeAccountWrite,
    ForgeCredentialInfo, ForgeCredentialKind, ForgeCredentialStatus, NewForgeCredential,
    RepoSelection, Store, StoreError,
};

/// How many repositories `check_pat` probes at once.
pub const CHECK_CONCURRENCY: usize = 4;

/// How often installations are read again from GitHub.
pub const ACCOUNTS_REFRESH: std::time::Duration = std::time::Duration::from_secs(3600);

#[derive(Debug, thiserror::Error)]
pub enum ForgeCredentialError {
    #[error("storing a credential needs AXL_SECRET_KEY")]
    NoSecretKey,
    #[error("GitHub rejected the token")]
    Rejected,
    #[error(transparent)]
    AppKey(#[from] AppKeyError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error("no GitHub App is configured")]
    NoApp,
    #[error("GitHub shows no installation {0} of this App")]
    NoInstallation(i64),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What `confirm_installer` found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerProof {
    /// The installing user can access the installation.
    Confirmed,
    /// The user's installations of this App do not include it.
    NotListed,
    /// GitHub refused the code (expired, used, another App's) or the token it gave.
    BadCode,
    /// The App has no OAuth client ID and secret, so nothing can be confirmed.
    NoOAuthClient,
}

/// What `check_pat` found: whose token it is, when it expires, and what it may do per repo.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenCheck {
    pub login: String,
    #[serde(with = "time::serde::rfc3339::option", default)]
    pub expires_at: Option<time::OffsetDateTime>,
    pub repos: Vec<RepoCheck>,
}

impl TokenCheck {
    /// The `permissions` JSON a stored token keeps: `{"checked_at": …, "repos": [RepoCheck]}`.
    pub fn stored_json(&self, checked_at: time::OffsetDateTime) -> serde_json::Value {
        serde_json::json!({
            "checked_at": checked_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
            "repos": self.repos,
        })
    }
}

/// What one installation sync did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Installations bound to this scope by this sync.
    pub bound: usize,
    /// Installations already bound, refreshed.
    pub refreshed: usize,
    /// Bound installations GitHub no longer lists, marked removed.
    pub removed: usize,
    /// Installations GitHub lists that are not bound to this scope (signed-state mode).
    pub unbound: Vec<i64>,
}

pub struct ForgeCredentialService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    resolver: Arc<CredentialResolver>,
}

fn store_purpose(purpose: TokenPurpose) -> CredentialPurpose {
    match purpose {
        TokenPurpose::Read => CredentialPurpose::Read,
        TokenPurpose::Merge => CredentialPurpose::Merge,
    }
}

impl ForgeCredentialService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        resolver: Arc<CredentialResolver>,
    ) -> Self {
        Self {
            store,
            clock,
            resolver,
        }
    }

    pub fn resolver(&self) -> &Arc<CredentialResolver> {
        &self.resolver
    }

    /// The service clock's current time.
    pub fn now(&self) -> time::OffsetDateTime {
        self.clock.now()
    }

    /// Checks a personal token without storing it: `GET /user` must accept it (else
    /// `Rejected`), then each of `repos` is probed for `purpose` (`github::verify`). Needs no
    /// `AXL_SECRET_KEY`.
    pub async fn check_pat(
        &self,
        purpose: TokenPurpose,
        token: &SecretString,
        repos: &[String],
    ) -> Result<TokenCheck, ForgeCredentialError> {
        let secret = SecretToken::new(token.expose_secret().trim().to_string());
        let user = self
            .resolver
            .app_client()
            .token_user(&secret)
            .await?
            .ok_or(ForgeCredentialError::Rejected)?;
        let verifier = TokenVerifier::new(self.resolver.api_url().to_string());
        // A few repos at a time, in their order, so many repos stay quick without a burst.
        let mut checks: Vec<RepoCheck> = Vec::with_capacity(repos.len());
        for chunk in repos.chunks(CHECK_CONCURRENCY) {
            let batch = chunk
                .iter()
                .map(|repo| verifier.check(&secret, repo, purpose));
            checks.extend(futures_util::future::join_all(batch).await);
        }
        Ok(TokenCheck {
            login: user.login,
            expires_at: user.expires_at,
            repos: checks,
        })
    }

    /// Stores a personal token for `purpose`, after `GET /user` accepts it. Refused without
    /// `AXL_SECRET_KEY` (nothing is sent then). Replaces the purpose's current token.
    /// `permissions` is what `check_pat` found (`TokenCheck::stored_json`), kept for
    /// `axl github status`.
    pub async fn store_pat(
        &self,
        purpose: TokenPurpose,
        token: SecretString,
        by: &str,
        permissions: Option<serde_json::Value>,
    ) -> Result<ForgeCredentialInfo, ForgeCredentialError> {
        let key = self
            .resolver
            .secret_key()
            .ok_or(ForgeCredentialError::NoSecretKey)?;
        let text = token.expose_secret().trim().to_string();
        let user = self
            .resolver
            .app_client()
            .token_user(&SecretToken::new(text.clone()))
            .await?
            .ok_or(ForgeCredentialError::Rejected)?;
        let host = self.resolver.host().to_string();
        let purpose = store_purpose(purpose);
        let aad = seal::credential_aad(FORGE, &host, ForgeCredentialKind::Pat, purpose);
        let sealed = seal::seal_credential(key, &aad, &text);
        let last4: String = {
            let chars: Vec<char> = text.chars().collect();
            chars[chars.len().saturating_sub(4)..].iter().collect()
        };
        let info = self
            .store
            .put_forge_credential(&NewForgeCredential {
                forge: FORGE,
                host: &host,
                kind: ForgeCredentialKind::Pat,
                purpose,
                sealed: &sealed.sealed,
                key_id: &sealed.key_id,
                last4: Some(&last4),
                account_login: Some(&user.login),
                permissions: permissions.as_ref(),
                expires_at: user.expires_at,
                created_by: by,
                now: self.clock.now(),
            })
            .await?;
        self.resolver.invalidate();
        Ok(info)
    }

    /// Stores the GitHub App's ID, private key and webhook secret, after GitHub accepts the
    /// App's signed token (`GET /app`). Refused without `AXL_SECRET_KEY`.
    pub async fn store_app(
        &self,
        app_id: String,
        private_key_pem: &str,
        webhook_secret: Option<String>,
        by: &str,
    ) -> Result<ForgeCredentialInfo, ForgeCredentialError> {
        self.store_app_with_oauth(app_id, private_key_pem, webhook_secret, None, by)
            .await
    }

    /// `store_app`, plus the App's OAuth client (the manifest conversion's `client_id` and
    /// `client_secret`), sealed with the rest. A hosted server's install callback needs it to
    /// confirm who installed the App.
    pub async fn store_app_with_oauth(
        &self,
        app_id: String,
        private_key_pem: &str,
        webhook_secret: Option<String>,
        oauth: Option<OAuthClient>,
        by: &str,
    ) -> Result<ForgeCredentialInfo, ForgeCredentialError> {
        let key = self
            .resolver
            .secret_key()
            .ok_or(ForgeCredentialError::NoSecretKey)?;
        let app = AppSecrets::new(app_id.trim().to_string(), private_key_pem, webhook_secret)?
            .with_oauth(oauth);
        let slug = self
            .resolver
            .app_client()
            .app_slug(&app, self.clock.now())
            .await?;
        let host = self.resolver.host().to_string();
        let aad = seal::credential_aad(
            FORGE,
            &host,
            ForgeCredentialKind::App,
            CredentialPurpose::Any,
        );
        let sealed = seal::seal_credential(key, &aad, app.to_stored_json().expose_secret());
        let info = self
            .store
            .put_forge_credential(&NewForgeCredential {
                forge: FORGE,
                host: &host,
                kind: ForgeCredentialKind::App,
                purpose: CredentialPurpose::Any,
                sealed: &sealed.sealed,
                key_id: &sealed.key_id,
                last4: None,
                account_login: Some(&slug),
                permissions: None,
                expires_at: None,
                created_by: by,
                now: self.clock.now(),
            })
            .await?;
        self.resolver.invalidate();
        Ok(info)
    }

    /// Revokes a stored credential (its sealed value is wiped). `false` when it was revoked
    /// already or is unknown.
    pub async fn revoke(&self, id: Uuid) -> Result<bool, ForgeCredentialError> {
        let done = self
            .store
            .set_forge_credential_status(id, ForgeCredentialStatus::Revoked, None, self.clock.now())
            .await?;
        self.resolver.invalidate();
        Ok(done)
    }

    /// The current stored credentials, without secrets.
    pub async fn list(&self) -> Result<Vec<ForgeCredentialInfo>, ForgeCredentialError> {
        let mut rows = self.store.list_forge_credentials().await?;
        // The findings embeddings key shares the table; it is not a forge credential.
        rows.retain(|r| r.forge != crate::service::embeddings::FORGE);
        Ok(rows)
    }

    /// The repositories an installation grants: none listed for `All`, else read with a
    /// fresh installation token. `None` when that read fails (the caller keeps what it had).
    async fn repositories(&self, app: &AppSecrets, inst: &Installation) -> Option<Vec<String>> {
        if inst.selection == RepoSelection::All {
            return Some(Vec::new());
        }
        if inst.suspended {
            return None;
        }
        let client = self.resolver.app_client();
        let token = client
            .mint(app, inst.id, &inst.account_login, self.clock.now())
            .await
            .ok()?;
        client.installation_repos(&token.token).await.ok()
    }

    async fn record(
        &self,
        app: &AppSecrets,
        inst: &Installation,
        previous: Option<&ForgeAccount>,
        binding: AccountBinding,
    ) -> Result<ForgeAccount, ForgeCredentialError> {
        let repositories = match self.repositories(app, inst).await {
            Some(r) => r,
            None => previous.map(|p| p.repositories.clone()).unwrap_or_default(),
        };
        let host = self.resolver.host().to_string();
        let external_id = inst.id.to_string();
        Ok(self
            .store
            .upsert_forge_account(&ForgeAccountWrite {
                forge: FORGE,
                host: &host,
                external_id: &external_id,
                account_login: &inst.account_login,
                account_kind: &inst.account_kind,
                app_id: &app.app_id,
                selection: inst.selection,
                repositories: &repositories,
                permissions: &inst.permissions,
                events: &inst.events,
                status: if inst.suspended {
                    AccountStatus::Suspended
                } else {
                    AccountStatus::Active
                },
                binding,
                now: self.clock.now(),
            })
            .await?)
    }

    /// Reads the App's installations. With `Binding::Auto` each is bound to this scope; with
    /// `SignedState` only those already bound are refreshed and the rest are reported
    /// unbound. A bound installation GitHub no longer lists is marked removed, only after
    /// the whole list was read: a failed or incomplete listing changes nothing and returns
    /// the error.
    pub async fn sync_installations(&self) -> Result<SyncReport, ForgeCredentialError> {
        let app = self
            .resolver
            .app()
            .await?
            .ok_or(ForgeCredentialError::NoApp)?;
        let now = self.clock.now();
        let installations = self.resolver.app_client().installations(&app, now).await?;
        let host = self.resolver.host().to_string();
        let existing = self.store.list_forge_accounts(FORGE, &host).await?;
        let mut report = SyncReport::default();
        for inst in &installations {
            let id = inst.id.to_string();
            let previous = existing.iter().find(|a| a.external_id == id);
            match (previous, self.resolver.binding()) {
                (Some(p), _) => {
                    self.record(&app, inst, Some(p), p.binding).await?;
                    report.refreshed += 1;
                }
                (None, Binding::Auto) => {
                    self.record(&app, inst, None, AccountBinding::Auto).await?;
                    report.bound += 1;
                }
                (None, Binding::SignedState) => report.unbound.push(inst.id),
            }
        }
        for gone in existing.iter().filter(|a| {
            a.app_id == app.app_id
                && a.status != AccountStatus::Removed
                && !installations
                    .iter()
                    .any(|i| i.id.to_string() == a.external_id)
        }) {
            self.store
                .set_forge_account_status(
                    FORGE,
                    &host,
                    &gone.external_id,
                    AccountStatus::Removed,
                    now,
                )
                .await?;
            report.removed += 1;
        }
        self.resolver.invalidate();
        Ok(report)
    }

    /// Whether the user who completed an install can access `installation_id`: exchanges the
    /// OAuth `code` GitHub sent to the install callback for a user-to-server token and reads
    /// `GET /user/installations`. Neither the code nor the token is kept or logged.
    pub async fn confirm_installer(
        &self,
        code: &str,
        installation_id: i64,
    ) -> Result<InstallerProof, ForgeCredentialError> {
        let app = self
            .resolver
            .app()
            .await?
            .ok_or(ForgeCredentialError::NoApp)?;
        let Some(oauth) = app.oauth() else {
            return Ok(InstallerProof::NoOAuthClient);
        };
        let client = self.resolver.app_client();
        let Some(token) = client.exchange_oauth_code(oauth, code).await? else {
            return Ok(InstallerProof::BadCode);
        };
        Ok(match client.user_installation_ids(&token).await? {
            None => InstallerProof::BadCode,
            Some(ids) if ids.contains(&installation_id) => InstallerProof::Confirmed,
            Some(_) => InstallerProof::NotListed,
        })
    }

    /// Binds installation `installation_id` to this scope, for a caller that has already
    /// verified a signed install `state` naming this scope (`delivery::install_state`).
    pub async fn bind_installation(
        &self,
        installation_id: i64,
    ) -> Result<ForgeAccount, ForgeCredentialError> {
        let app = self
            .resolver
            .app()
            .await?
            .ok_or(ForgeCredentialError::NoApp)?;
        let inst = self
            .resolver
            .app_client()
            .installation(&app, installation_id, self.clock.now())
            .await?
            .ok_or(ForgeCredentialError::NoInstallation(installation_id))?;
        let host = self.resolver.host().to_string();
        let existing = self.store.list_forge_accounts(FORGE, &host).await?;
        let previous = existing
            .iter()
            .find(|a| a.external_id == installation_id.to_string());
        let account = self
            .record(&app, &inst, previous, AccountBinding::State)
            .await?;
        self.resolver.invalidate();
        Ok(account)
    }

    /// Syncs installations, then their repositories' projects
    /// (`ForgeProjectService::reconcile_all`), every `ACCOUNTS_REFRESH` until `shutdown`
    /// (startup syncs once). Runs on the leader only. A failure is logged and the next round
    /// tries again. Does nothing while no App is configured. Listings that change projects
    /// publish `ProjectsChanged` on `events`.
    pub async fn run_refresh(self: Arc<Self>, shutdown: Shutdown, events: crate::events::EventBus) {
        let projects = crate::service::forge_projects::ForgeProjectService::new(
            self.store.clone(),
            self.clock.clone(),
            self.resolver.clone(),
        )
        .with_events(events);
        loop {
            tokio::select! {
                _ = tokio::time::sleep(ACCOUNTS_REFRESH) => {}
                _ = shutdown.wait() => return,
            }
            match self.sync_installations().await {
                Ok(_) => {}
                Err(ForgeCredentialError::NoApp) => continue,
                Err(e) => eprintln!("axl: GitHub App: sync: {}: {e}", error_class(&e)),
            }
            if let Err(e) = projects.reconcile_all().await {
                eprintln!("axl: GitHub App: repositories: {}", error_class(&e));
            }
        }
    }
}

/// The class word of a service error, for log lines.
pub fn error_class(e: &ForgeCredentialError) -> &'static str {
    match e {
        ForgeCredentialError::NoSecretKey => "no_secret_key",
        ForgeCredentialError::Rejected => "invalid_credential",
        ForgeCredentialError::AppKey(_) => "app_key_invalid",
        ForgeCredentialError::Credential(c) => c.class(),
        ForgeCredentialError::NoApp => "no_app",
        ForgeCredentialError::NoInstallation(_) => "installation_missing",
        ForgeCredentialError::Store(_) => "store",
    }
}
