//! Projects from the GitHub App (docs/superpowers/specs/2026-12-12-github-app-projects-design.md):
//! every repository an installation bound to this scope grants becomes a project, linked
//! through `project_forge_repos` (`Store::sync_forge_repos`).
//!
//! [`ForgeProjectService::reconcile_account`] mints the installation's token, lists its
//! repositories (an "all repositories" installation as well as a "selected" one) and records
//! the listing. A listing that stopped early (past the page cap, at a rate limit, at a
//! failed page) is recorded as partial, so nothing is marked gone. A removed or suspended
//! installation is recorded as a complete, empty listing: all its links stop being visible.
//! Nothing is ever deleted.
//!
//! Callers: the installation webhooks (after `sync_installations`, for the account the
//! delivery names; the payload is only a hint, the service always re-lists), startup, and
//! the leader's hourly refresh (`ForgeCredentialService::run_refresh`).

use std::sync::Arc;

use crate::clock::Clock;
use crate::delivery::github::credentials::CredentialError;
use crate::delivery::github::resolver::{CredentialResolver, FORGE};
use crate::events::{Event, EventBus};
use crate::service::forge_credentials::ForgeCredentialError;
use crate::store::{
    AccountStatus, ForgeAccount, ForgeRepoSeen, ForgeRepoSync, ForgeRepoSyncOutcome, Store,
};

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

pub struct ForgeProjectService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    resolver: Arc<CredentialResolver>,
    /// Where `ProjectsChanged` goes after a listing changed projects (`with_events`).
    events: Option<EventBus>,
}

/// How many projects a listing changed for the UI: created, newly linked, gone or back,
/// or archived or unarchived on the forge (the Projects page's Archived filter). Any other
/// refreshed link (or a rename, which is also counted as refreshed or back) changes no list.
pub fn projects_changed(o: &ForgeRepoSyncOutcome) -> u64 {
    o.created + o.linked + o.gone + o.back + o.archived_changed
}

/// The project key of repository `full_name` on `host`, as the bridge normalises a remote
/// (`github.com/acme/web`, lowercase).
pub fn repo_key(host: &str, full_name: &str) -> String {
    format!("{host}/{full_name}").to_ascii_lowercase()
}

impl ForgeProjectService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        resolver: Arc<CredentialResolver>,
    ) -> Self {
        Self {
            store,
            clock,
            resolver,
            events: None,
        }
    }

    /// Publishes `ProjectsChanged` on `bus` after each listing that changed projects.
    pub fn with_events(mut self, bus: EventBus) -> Self {
        self.events = Some(bus);
        self
    }

    /// Lists `account`'s repositories and records them (see the module docs).
    pub async fn reconcile_account(
        &self,
        account: &ForgeAccount,
    ) -> Result<ForgeRepoSyncOutcome, ForgeCredentialError> {
        Ok(self.reconcile_listed(account).await?.0)
    }

    /// `reconcile_account`, and whether the listing was read to its end.
    async fn reconcile_listed(
        &self,
        account: &ForgeAccount,
    ) -> Result<(ForgeRepoSyncOutcome, bool), ForgeCredentialError> {
        let run_started = self.clock.now();
        if account.status != AccountStatus::Active {
            return Ok((self.record(account, &[], true, run_started).await?, true));
        }
        let app = self
            .resolver
            .app()
            .await?
            .ok_or(ForgeCredentialError::NoApp)?;
        let id: i64 = account
            .external_id
            .parse()
            .map_err(|_| CredentialError::Listing("installation id is not a number".into()))?;
        let client = self.resolver.app_client();
        let token = match client
            .mint(&app, id, &account.account_login, self.clock.now())
            .await
        {
            Ok(t) => t,
            // GitHub says the installation is suspended or gone: it grants nothing now. A
            // rate-limited mint is another error (`Mint`), so it hides nothing.
            Err(
                CredentialError::InstallationSuspended { .. }
                | CredentialError::InstallationMissing { .. },
            ) => return Ok((self.record(account, &[], true, run_started).await?, true)),
            Err(e) => return Err(e.into()),
        };
        let listing = client.list_installation_repos(&token.token).await?;
        let host = account.host.as_str();
        let seen: Vec<ForgeRepoSeen> = listing
            .repos
            .iter()
            .map(|r| ForgeRepoSeen {
                key: repo_key(host, &r.full_name),
                display_name: r
                    .full_name
                    .rsplit('/')
                    .next()
                    .unwrap_or(&r.full_name)
                    .to_string(),
                repo_id: r.id,
                full_name: r.full_name.clone(),
                archived: r.archived,
            })
            .collect();
        let outcome = self
            .record(account, &seen, listing.complete, run_started)
            .await?;
        Ok((outcome, listing.complete))
    }

    /// Reconciles every installation bound to this scope, or only `installation` (its
    /// external id), and reports each: what changed, whether its listing was complete, or
    /// why it failed (the others still run). `None` when `installation` is not bound here.
    pub async fn reconcile_report(
        &self,
        installation: Option<&str>,
    ) -> Result<Option<Vec<AccountReconcile>>, ForgeCredentialError> {
        let host = self.resolver.host().to_string();
        let accounts = self.store.list_forge_accounts(FORGE, &host).await?;
        let picked: Vec<&ForgeAccount> = accounts
            .iter()
            .filter(|a| installation.is_none_or(|id| a.external_id == id))
            .collect();
        if installation.is_some() && picked.is_empty() {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(picked.len());
        for a in picked {
            let result = self.reconcile_listed(a).await;
            let (o, complete, error) = match result {
                Ok((o, complete)) => (o, complete, None),
                Err(e) => (
                    ForgeRepoSyncOutcome::default(),
                    false,
                    Some(format!(
                        "{}: {e}",
                        crate::service::forge_credentials::error_class(&e)
                    )),
                ),
            };
            out.push(AccountReconcile {
                installation: a.external_id.clone(),
                account: a.account_login.clone(),
                created: o.created,
                linked: o.linked,
                refreshed: o.refreshed,
                gone: o.gone,
                back: o.back,
                renamed: o.renamed,
                skipped_local: o.skipped_local,
                complete,
                error,
            });
        }
        Ok(Some(out))
    }

    /// `reconcile_account` for the installation `external_id`, if it is bound to this scope.
    pub async fn reconcile_installation(
        &self,
        external_id: &str,
    ) -> Result<Option<ForgeRepoSyncOutcome>, ForgeCredentialError> {
        let host = self.resolver.host().to_string();
        let accounts = self.store.list_forge_accounts(FORGE, &host).await?;
        match accounts.iter().find(|a| a.external_id == external_id) {
            Some(a) => Ok(Some(self.reconcile_account(a).await?)),
            None => Ok(None),
        }
    }

    /// `reconcile_account` for every installation bound to this scope, one after another; a
    /// failed one is logged and the rest still run. Returns how many failed.
    pub async fn reconcile_all(&self) -> Result<usize, ForgeCredentialError> {
        let host = self.resolver.host().to_string();
        let accounts = self.store.list_forge_accounts(FORGE, &host).await?;
        let mut failed = 0;
        for a in &accounts {
            // Only the error's class word is logged: no account login, installation id or
            // error text (which can name them) reaches the log.
            if let Err(e) = self.reconcile_account(a).await {
                failed += 1;
                eprintln!(
                    "axl: GitHub App: an installation's repositories: {}",
                    crate::service::forge_credentials::error_class(&e)
                );
            }
        }
        Ok(failed)
    }

    async fn record(
        &self,
        account: &ForgeAccount,
        repos: &[ForgeRepoSeen],
        complete: bool,
        run_started: time::OffsetDateTime,
    ) -> Result<ForgeRepoSyncOutcome, ForgeCredentialError> {
        let outcome = self
            .store
            .sync_forge_repos(ForgeRepoSync {
                forge: FORGE,
                host: &account.host,
                account_external_id: &account.external_id,
                repos,
                complete,
                run_started,
                now: self.clock.now(),
            })
            .await?;
        let changed = projects_changed(&outcome);
        if changed > 0
            && let Some(bus) = &self.events
        {
            bus.emit(Event::ProjectsChanged { changed }).await;
        }
        Ok(outcome)
    }
}

/// Hides project `id` from the default lists, or shows it again (`Store::set_project_hidden`),
/// then publishes `ProjectsChanged` so open pages re-read their pickers. The UI's Hide and
/// Unhide go through here.
pub async fn set_project_hidden(
    store: &dyn Store,
    bus: &EventBus,
    id: crate::domain::ProjectId,
    hidden: bool,
    now: time::OffsetDateTime,
) -> crate::store::StoreResult<()> {
    store.set_project_hidden(id, hidden, now).await?;
    bus.emit(Event::ProjectsChanged { changed: 1 }).await;
    Ok(())
}
