//! The one seam through which code reaches GitHub credentials.
//!
//! v1 ships `StaticToken` (the `AXL_GITHUB_TOKEN` variable, the same token for every repo).
//! A GitHub App installation or a user's OAuth grant can replace it later: each only needs
//! the per-repo, per-purpose lookup of `GithubCredentials::token_for`.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};

use crate::delivery::links::RepoRef;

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

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(***)")
    }
}

/// What a token is wanted for. The poller only reads; the task page's **Merge PR** asks for
/// `Merge`, which a provider may answer with a different (write-capable) credential or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenPurpose {
    /// Pull requests, reviews, review comments, check runs and commit statuses.
    Read,
    /// Merging a pull request (async API, or sync API on GHES): Contents repository
    /// permission write.
    Merge,
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("GitHub credentials are unavailable")]
    Unavailable,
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
    /// What the poller and every read use.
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
        match purpose {
            TokenPurpose::Read => self.0.read.token_for(repo, purpose).await,
            TokenPurpose::Merge => match &self.0.merge {
                Some(merge) => merge.token_for(repo, purpose).await,
                None => Ok(None),
            },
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
}
