//! The one seam through which code reaches GitHub credentials.
//!
//! A provider answers per repo and purpose (`GithubCredentials::token_for`), and says which
//! credential answered (`resolve`, `source_for`) so errors, logs and the engine's
//! per-credential limits can name it. `PurposeTokens` is the env pair (`AXL_GITHUB_TOKEN`,
//! `AXL_GITHUB_MERGE_TOKEN`); `StaticToken` one token for everything (tests, embedders).

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;

use super::capability::Judged;
use crate::delivery::links::RepoRef;
use crate::domain::{AgentId, ProjectId, TaskId};
use crate::shared::github_capability::Capability;

/// The task a review request or review-thread reply is posted for, passed to
/// `GithubCredentials::resolve_pat` and `pat_login`. Axle's own providers ignore it (one
/// owner per workspace); an embedder can map it to a user and answer with that user's token
/// and login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewContext {
    pub task: TaskId,
    pub project: ProjectId,
    /// The agent that owns the task, when one does.
    pub task_owner: Option<AgentId>,
}

impl ReviewContext {
    pub fn of(task: &crate::domain::Task) -> Self {
        Self {
            task: task.id,
            project: task.project_id,
            task_owner: task.owner_agent_id,
        }
    }
}

/// A GitHub token. It has no `Display`, its `Debug` is redacted, and only the client reads
/// the text (to build the `Authorization` header).
#[derive(Clone)]
pub struct SecretToken(SecretString);

impl SecretToken {
    pub fn new(token: String) -> Self {
        Self(SecretString::from(token))
    }

    /// The token text, for the `Authorization` header only.
    pub(crate) fn expose(&self) -> &str {
        self.0.expose_secret()
    }
}

/// Equal when the token text is (for tests and caches; never printed).
impl PartialEq for SecretToken {
    fn eq(&self, other: &Self) -> bool {
        self.expose() == other.expose()
    }
}

impl Eq for SecretToken {}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(***)")
    }
}

/// What a token is wanted for. The delivery engine reads with `Read`; the task page's **Merge PR** asks for
/// `Merge`, which a provider may answer with a different (write-capable) credential or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenPurpose {
    /// Pull requests, reviews, review comments, check runs and commit statuses.
    Read,
    /// Merging a pull request (async API, or sync API on GHES): Contents repository
    /// permission write.
    Merge,
}

impl TokenPurpose {
    /// `read` or `merge`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Merge => "merge",
        }
    }
}

/// Which credential answered a request. Built from ids, purposes and variable names only,
/// never from token text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CredentialSource {
    /// A GitHub App installation token.
    App {
        installation_id: i64,
        account: String,
    },
    /// A token stored (sealed) in `forge_credentials`.
    StoredPat {
        id: Uuid,
        purpose: TokenPurpose,
        last4: String,
    },
    /// An env token: `AXL_GITHUB_TOKEN` or `AXL_GITHUB_MERGE_TOKEN`.
    Env { var: &'static str },
    /// `StaticToken`: one configured token (tests, embedders).
    Static,
}

impl CredentialSource {
    /// A short, secret-free label for people: `app:installation/7`,
    /// `pat:stored/read/<first 8 of id>`, `env:AXL_GITHUB_TOKEN`, `static`. Two stored
    /// tokens made within about a minute share a label (a UUIDv7's first 8 hex digits are
    /// timestamp bits), so nothing is keyed by it: see `key`.
    pub fn label(&self) -> String {
        match self {
            Self::App {
                installation_id, ..
            } => format!("app:installation/{installation_id}"),
            Self::StoredPat { id, purpose, .. } => {
                let id = id.simple().to_string();
                format!("pat:stored/{}/{}", purpose.as_str(), &id[..8])
            }
            Self::Env { var } => format!("env:{var}"),
            Self::Static => "static".to_string(),
        }
    }

    /// A stable, secret-free key unique to the credential: `app:installation/7`,
    /// `pat:stored/read/<full id>`, `env:AXL_GITHUB_TOKEN`, `static`. It keys the engine's
    /// per-credential lanes and fills `pr_snapshots.credential`, so a replaced stored token
    /// neither inherits the old one's backoff and budget nor reads as it in a snapshot.
    pub fn key(&self) -> String {
        match self {
            Self::StoredPat { id, purpose, .. } => {
                format!("pat:stored/{}/{}", purpose.as_str(), id.simple())
            }
            _ => self.label(),
        }
    }

    /// The credential's name at the start of an error: `App`, `Stored read token`,
    /// `AXL_GITHUB_TOKEN`, `Token`.
    pub fn short(&self) -> String {
        match self {
            Self::App { .. } => "App".to_string(),
            Self::StoredPat { purpose, .. } => format!("Stored {} token", purpose.as_str()),
            Self::Env { var } => (*var).to_string(),
            Self::Static => "Token".to_string(),
        }
    }

    /// The credential in a sentence: `GitHub App installation 7 (acme)`,
    /// `stored read token …abcd`, `AXL_GITHUB_TOKEN`, `the configured token`.
    pub fn describe(&self) -> String {
        match self {
            Self::App {
                installation_id,
                account,
            } => format!("GitHub App installation {installation_id} ({account})"),
            Self::StoredPat { purpose, last4, .. } => {
                format!("stored {} token …{last4}", purpose.as_str())
            }
            Self::Env { var } => (*var).to_string(),
            Self::Static => "the configured token".to_string(),
        }
    }
}

/// A token and the credential it came from.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub token: SecretToken,
    pub source: CredentialSource,
}

/// Why the chosen credential could not be used, named so the owner can act on it. The
/// resolver never tries another credential after one of these.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("GitHub credentials are unavailable")]
    Unavailable,
    #[error("{what} is stored, but AXL_SECRET_KEY is not set")]
    NoSecretKey { what: String },
    #[error("{what} was stored under key {key_id}; AXL_SECRET_KEY is another key: store it again")]
    KeyMismatch { what: String, key_id: String },
    #[error("{what} does not open: store it again")]
    Corrupt { what: String },
    #[error("GitHub rejected {what}; store a new one{}", .reason.as_ref().map(|r| format!(" ({r})")).unwrap_or_default())]
    Invalid {
        what: String,
        reason: Option<String>,
    },
    #[error("the GitHub App private key is not a usable RSA key")]
    AppKey,
    #[error("GitHub rejected the App's signed token: check the App ID and private key")]
    AppAuth,
    #[error("the GitHub App installation {installation_id} ({account}) is suspended")]
    InstallationSuspended {
        installation_id: i64,
        account: String,
    },
    #[error("the GitHub App installation {installation_id} ({account}) no longer exists")]
    InstallationMissing {
        installation_id: i64,
        account: String,
    },
    #[error("could not get a GitHub App installation token ({0})")]
    Mint(String),
    /// The App's installation list failed or ended early; nothing was changed from it.
    #[error("could not list the GitHub App's installations ({0})")]
    Listing(String),
}

impl CredentialError {
    /// The stable word for logs, work rows and metrics.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Unavailable => "credentials_unavailable",
            Self::NoSecretKey { .. } => "no_secret_key",
            Self::KeyMismatch { .. } => "key_mismatch",
            Self::Corrupt { .. } => "credential_corrupt",
            Self::Invalid { .. } => "invalid_credential",
            Self::AppKey => "app_key_invalid",
            Self::AppAuth => "app_auth_failed",
            Self::InstallationSuspended { .. } => "installation_suspended",
            Self::InstallationMissing { .. } => "installation_missing",
            Self::Mint(_) => "token_mint_failed",
            Self::Listing(_) => "installation_list_failed",
        }
    }
}

#[async_trait]
pub trait GithubCredentials: Send + Sync {
    /// The token to use for one repository and purpose, or `None` when this provider has none
    /// for it.
    async fn token_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError>;

    /// The token and the credential it came from. The default names it `Static`.
    async fn resolve(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        Ok(self.token_for(repo, purpose).await?.map(|token| Resolved {
            token,
            source: CredentialSource::Static,
        }))
    }

    /// Which credential `resolve` would use, without minting or opening one where the
    /// provider can tell. The default resolves.
    async fn source_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<CredentialSource>, CredentialError> {
        Ok(self.resolve(repo, purpose).await?.map(|r| r.source))
    }

    /// GitHub answered 401 to a request made with `source`. The default does nothing.
    async fn report_unauthorized(&self, _source: &CredentialSource) {}

    /// The owner's own write token for `repo`, never the GitHub App
    /// (`review.request_as = pat`): a review bot that ignores requests from app accounts
    /// answers one posted with it. `ctx` names the task it is for; returning `None` makes the
    /// caller post with the App. The default is the write credential unless it is the App.
    async fn resolve_pat(
        &self,
        repo: &RepoRef,
        _ctx: &ReviewContext,
    ) -> Result<Option<Resolved>, CredentialError> {
        Ok(self
            .resolve(repo, TokenPurpose::Merge)
            .await?
            .filter(|r| !matches!(r.source, CredentialSource::App { .. })))
    }

    /// The GitHub login of the token `resolve_pat` gives for `ctx`, when known: review
    /// requests name it. The default knows none.
    async fn pat_login(&self, _ctx: &ReviewContext) -> Option<String> {
        None
    }

    /// What the credential `resolve` would use may do on `repo`: a verdict for each of
    /// `caps` (`None`: what `needed` asks of its kind), from what Axle has recorded, with no
    /// GitHub call. `None` when there is no credential. The default records nothing, so
    /// every verdict is `Unknown` (`delivery::github::capability`).
    async fn capabilities(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
        caps: Option<&[Capability]>,
    ) -> Result<Option<Judged>, CredentialError> {
        Ok(self
            .source_for(repo, purpose)
            .await?
            .map(|source| super::capability::unrecorded(&source, purpose, caps)))
    }
}

/// One token per purpose, the same for every repo: `AXL_GITHUB_TOKEN` reads,
/// `AXL_GITHUB_MERGE_TOKEN` merges. With no merge token nothing can merge, so the read token
/// can stay read-only.
#[derive(Debug, Clone)]
pub struct PurposeTokens {
    pub read: Option<SecretToken>,
    pub merge: Option<SecretToken>,
}

#[async_trait]
impl GithubCredentials for PurposeTokens {
    async fn token_for(
        &self,
        _repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        Ok(match purpose {
            TokenPurpose::Read => self.read.clone(),
            TokenPurpose::Merge => self.merge.clone(),
        })
    }

    async fn resolve(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        let token = self.token_for(repo, purpose).await?;
        Ok(token.map(|token| Resolved {
            token,
            source: Self::source(purpose),
        }))
    }

    async fn source_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<CredentialSource>, CredentialError> {
        let token = self.token_for(repo, purpose).await?;
        Ok(token.map(|_| Self::source(purpose)))
    }
}

impl PurposeTokens {
    fn source(purpose: TokenPurpose) -> CredentialSource {
        CredentialSource::Env {
            var: match purpose {
                TokenPurpose::Read => "AXL_GITHUB_TOKEN",
                TokenPurpose::Merge => "AXL_GITHUB_MERGE_TOKEN",
            },
        }
    }
}

/// The same token (or none) for every repo and purpose.
#[derive(Debug, Clone)]
pub struct StaticToken(pub Option<SecretToken>);

#[async_trait]
impl GithubCredentials for StaticToken {
    async fn token_for(
        &self,
        _repo: &RepoRef,
        _purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        Ok(self.0.clone())
    }
}

/// The read and merge providers of one scope's GitHub source (see `AppState::with_github`).
/// With no `merge` provider nothing can merge, so **Merge PR** is not offered.
#[derive(Clone)]
pub struct GithubProviders {
    /// What every read uses (the delivery engine's observations).
    pub read: Arc<dyn GithubCredentials>,
    /// What **Merge PR** uses; `None` turns merging off.
    pub merge: Option<Arc<dyn GithubCredentials>>,
}

/// `Read` from the read provider, `Merge` from the merge provider (`None` without one): the
/// credentials of the client **Merge PR** uses.
#[derive(Clone)]
pub struct ByPurpose(pub GithubProviders);

#[async_trait]
impl GithubCredentials for ByPurpose {
    async fn token_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<SecretToken>, CredentialError> {
        match self.provider(purpose) {
            Some(p) => p.token_for(repo, purpose).await,
            None => Ok(None),
        }
    }

    async fn resolve(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<Resolved>, CredentialError> {
        match self.provider(purpose) {
            Some(p) => p.resolve(repo, purpose).await,
            None => Ok(None),
        }
    }

    async fn source_for(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
    ) -> Result<Option<CredentialSource>, CredentialError> {
        match self.provider(purpose) {
            Some(p) => p.source_for(repo, purpose).await,
            None => Ok(None),
        }
    }

    async fn resolve_pat(
        &self,
        repo: &RepoRef,
        ctx: &ReviewContext,
    ) -> Result<Option<Resolved>, CredentialError> {
        match &self.0.merge {
            Some(p) => p.resolve_pat(repo, ctx).await,
            None => Ok(None),
        }
    }

    async fn capabilities(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
        caps: Option<&[Capability]>,
    ) -> Result<Option<Judged>, CredentialError> {
        match self.provider(purpose) {
            Some(p) => p.capabilities(repo, purpose, caps).await,
            None => Ok(None),
        }
    }

    async fn pat_login(&self, ctx: &ReviewContext) -> Option<String> {
        match &self.0.merge {
            Some(p) => p.pat_login(ctx).await,
            None => None,
        }
    }

    async fn report_unauthorized(&self, source: &CredentialSource) {
        // A source names its provider's credential; tell both (each ignores what is not its).
        self.0.read.report_unauthorized(source).await;
        if let Some(merge) = &self.0.merge
            && !Arc::ptr_eq(merge, &self.0.read)
        {
            merge.report_unauthorized(source).await;
        }
    }
}

impl ByPurpose {
    fn provider(&self, purpose: TokenPurpose) -> Option<&Arc<dyn GithubCredentials>> {
        match purpose {
            TokenPurpose::Read => Some(&self.0.read),
            TokenPurpose::Merge => self.0.merge.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_token_debug_redacted() {
        let t = SecretToken::new("ghp_SECRET123".into());
        let shown = format!("{t:?} {:?}", StaticToken(Some(t.clone())));
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(shown.contains("SecretToken(***)"));
        assert_eq!(t.expose(), "ghp_SECRET123");
    }

    #[tokio::test]
    async fn static_token_any_repo() {
        let creds = StaticToken(Some(SecretToken::new("t0k".into())));
        for repo in ["acme/web", "other/thing"] {
            let repo = RepoRef::parse(repo).unwrap();
            let t = creds.token_for(&repo, TokenPurpose::Read).await.unwrap();
            assert_eq!(t.unwrap().expose(), "t0k");
        }
        let none = StaticToken(None)
            .token_for(&RepoRef::parse("a/b").unwrap(), TokenPurpose::Read)
            .await
            .unwrap();
        assert!(none.is_none());
    }

    #[tokio::test]
    async fn purpose_tokens_keep_merging_apart() {
        let repo = RepoRef::parse("acme/web").unwrap();
        let read_only = PurposeTokens {
            read: Some(SecretToken::new("r".into())),
            merge: None,
        };
        let r = read_only
            .token_for(&repo, TokenPurpose::Read)
            .await
            .unwrap();
        assert_eq!(r.unwrap().expose(), "r");
        assert!(
            read_only
                .token_for(&repo, TokenPurpose::Merge)
                .await
                .unwrap()
                .is_none()
        );
        let both = PurposeTokens {
            merge: Some(SecretToken::new("w".into())),
            ..read_only
        };
        let w = both.token_for(&repo, TokenPurpose::Merge).await.unwrap();
        assert_eq!(w.unwrap().expose(), "w");
    }

    #[tokio::test]
    async fn by_purpose_routes_each_purpose() {
        let repo = RepoRef::parse("acme/web").unwrap();
        let read: Arc<dyn GithubCredentials> =
            Arc::new(StaticToken(Some(SecretToken::new("r".into()))));
        let none = ByPurpose(GithubProviders {
            read: read.clone(),
            merge: None,
        });
        let r = none.token_for(&repo, TokenPurpose::Read).await.unwrap();
        assert_eq!(r.unwrap().expose(), "r");
        assert!(
            none.token_for(&repo, TokenPurpose::Merge)
                .await
                .unwrap()
                .is_none()
        );
        let both = ByPurpose(GithubProviders {
            read,
            merge: Some(Arc::new(StaticToken(Some(SecretToken::new("w".into()))))),
        });
        let w = both.token_for(&repo, TokenPurpose::Merge).await.unwrap();
        assert_eq!(w.unwrap().expose(), "w");
    }

    #[test]
    fn source_labels_are_secret_free() {
        let id = Uuid::parse_str("01900000-0000-7000-8000-000000001e03").unwrap();
        let app = CredentialSource::App {
            installation_id: 7,
            account: "acme".into(),
        };
        let pat = CredentialSource::StoredPat {
            id,
            purpose: TokenPurpose::Read,
            last4: "abcd".into(),
        };
        let env = CredentialSource::Env {
            var: "AXL_GITHUB_TOKEN",
        };
        assert_eq!(app.label(), "app:installation/7");
        assert_eq!(pat.label(), "pat:stored/read/01900000");
        assert!(!pat.label().contains("abcd"));
        assert_eq!(env.label(), "env:AXL_GITHUB_TOKEN");
        assert_eq!(CredentialSource::Static.label(), "static");
        assert_eq!(app.short(), "App");
        assert_eq!(pat.short(), "Stored read token");
        assert_eq!(env.short(), "AXL_GITHUB_TOKEN");
        assert_eq!(CredentialSource::Static.short(), "Token");
        assert_eq!(app.describe(), "GitHub App installation 7 (acme)");
        assert_eq!(pat.describe(), "stored read token …abcd");
        let merge = CredentialSource::StoredPat {
            id,
            purpose: TokenPurpose::Merge,
            last4: "wxyz".into(),
        };
        assert_eq!(merge.label(), "pat:stored/merge/01900000");
        assert_eq!(merge.key(), format!("pat:stored/merge/{}", id.simple()));
        assert_eq!(app.key(), app.label());
        assert_eq!(env.key(), env.label());
        assert_eq!(CredentialSource::Static.key(), "static");
        assert_eq!(merge.describe(), "stored merge token …wxyz");
    }

    #[tokio::test]
    async fn purpose_tokens_resolve_with_env_sources() {
        let repo = RepoRef::parse("acme/web").unwrap();
        let tokens = PurposeTokens {
            read: Some(SecretToken::new("r".into())),
            merge: Some(SecretToken::new("w".into())),
        };
        let r = tokens
            .resolve(&repo, TokenPurpose::Read)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.token.expose(), "r");
        assert_eq!(
            r.source,
            CredentialSource::Env {
                var: "AXL_GITHUB_TOKEN"
            }
        );
        let w = tokens.source_for(&repo, TokenPurpose::Merge).await.unwrap();
        assert_eq!(
            w,
            Some(CredentialSource::Env {
                var: "AXL_GITHUB_MERGE_TOKEN"
            })
        );
        let read_only = PurposeTokens {
            merge: None,
            ..tokens
        };
        assert!(
            read_only
                .resolve(&repo, TokenPurpose::Merge)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn by_purpose_keeps_sources() {
        let repo = RepoRef::parse("acme/web").unwrap();
        let env: Arc<dyn GithubCredentials> = Arc::new(PurposeTokens {
            read: Some(SecretToken::new("r".into())),
            merge: Some(SecretToken::new("w".into())),
        });
        let both = ByPurpose(GithubProviders {
            read: env.clone(),
            merge: Some(env),
        });
        let r = both
            .resolve(&repo, TokenPurpose::Read)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.source.label(), "env:AXL_GITHUB_TOKEN");
        let w = both.source_for(&repo, TokenPurpose::Merge).await.unwrap();
        assert_eq!(w.unwrap().label(), "env:AXL_GITHUB_MERGE_TOKEN");
    }

    #[tokio::test]
    async fn static_token_source_is_static() {
        let repo = RepoRef::parse("acme/web").unwrap();
        let creds = StaticToken(Some(SecretToken::new("t0k".into())));
        let r = creds
            .resolve(&repo, TokenPurpose::Read)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.source, CredentialSource::Static);
        assert_eq!(r.token.expose(), "t0k");
        assert!(
            StaticToken(None)
                .source_for(&repo, TokenPurpose::Read)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn credential_error_classes() {
        let what = || "stored read token …abcd".to_string();
        let cases = [
            (CredentialError::Unavailable, "credentials_unavailable"),
            (
                CredentialError::NoSecretKey { what: what() },
                "no_secret_key",
            ),
            (
                CredentialError::KeyMismatch {
                    what: what(),
                    key_id: "1a2b3c4d".into(),
                },
                "key_mismatch",
            ),
            (
                CredentialError::Corrupt { what: what() },
                "credential_corrupt",
            ),
            (
                CredentialError::Invalid {
                    what: what(),
                    reason: None,
                },
                "invalid_credential",
            ),
            (CredentialError::AppKey, "app_key_invalid"),
            (CredentialError::AppAuth, "app_auth_failed"),
            (
                CredentialError::InstallationSuspended {
                    installation_id: 7,
                    account: "acme".into(),
                },
                "installation_suspended",
            ),
            (
                CredentialError::InstallationMissing {
                    installation_id: 7,
                    account: "acme".into(),
                },
                "installation_missing",
            ),
            (
                CredentialError::Mint("HTTP 502".into()),
                "token_mint_failed",
            ),
        ];
        for (err, class) in cases {
            assert_eq!(err.class(), class, "{err}");
        }
    }

    #[test]
    fn errors_name_the_credential() {
        let err = CredentialError::KeyMismatch {
            what: "stored read token …abcd".into(),
            key_id: "1a2b3c4d".into(),
        };
        let text = err.to_string();
        assert!(text.contains("stored read token …abcd"), "{text}");
        assert!(text.contains("key 1a2b3c4d"), "{text}");
        assert!(text.contains("AXL_SECRET_KEY"), "{text}");
        let no_key = CredentialError::NoSecretKey {
            what: "stored read token …abcd".into(),
        }
        .to_string();
        assert!(no_key.contains("AXL_SECRET_KEY is not set"), "{no_key}");
        let suspended = CredentialError::InstallationSuspended {
            installation_id: 7,
            account: "acme".into(),
        }
        .to_string();
        assert!(suspended.contains("installation 7 (acme)"), "{suspended}");
        let invalid = CredentialError::Invalid {
            what: "stored merge token …wxyz".into(),
            reason: Some("GitHub answered 401".into()),
        }
        .to_string();
        assert!(
            invalid.contains("GitHub rejected stored merge token …wxyz"),
            "{invalid}"
        );
        assert!(invalid.contains("GitHub answered 401"), "{invalid}");
    }
}
