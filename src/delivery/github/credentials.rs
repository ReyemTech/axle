//! The one seam through which code reaches GitHub credentials.
//!
//! v1 ships `StaticToken` (the `AXL_GITHUB_TOKEN` variable, the same token for every repo).
//! A GitHub App installation or a user's OAuth grant can replace it later: each only needs
//! the per-repo, per-purpose lookup of `GithubCredentials::token_for`.

use std::fmt;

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

/// What a token is wanted for. v1 only ever reads; a later Merge button asks for `Write`
/// (a provider may then hand out a different, narrower or broader, credential).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenPurpose {
    /// Pull requests, reviews, review comments, check runs and commit statuses.
    Read,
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
}
