//! Whether one commit contains another, as the forge tells it: `stack_order` proves an upper
//! PR was rebased onto the chosen lower PR with it when the upper's stored commit list was cut
//! (GitHub lists a PR's last commits only), so the lower head is not in it.

use async_trait::async_trait;

use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;

/// Answers ancestry questions about a repository's commits.
#[async_trait]
pub trait Ancestry: Send + Sync {
    /// `Some(true)` when `descendant` contains `ancestor` (or is it), `Some(false)` when it
    /// does not, `None` when the forge could not tell (an error, an unknown commit).
    async fn contains(&self, repo: &RepoRef, ancestor: &str, descendant: &str) -> Option<bool>;
}

/// `GET /repos/{o}/{r}/compare/{ancestor}...{descendant}`: `ahead` or `identical` means the
/// descendant holds the ancestor; `behind` or `diverged` means it does not.
#[async_trait]
impl Ancestry for GithubClient {
    async fn contains(&self, repo: &RepoRef, ancestor: &str, descendant: &str) -> Option<bool> {
        let c = self.compare(repo, ancestor, descendant).await.ok()?;
        match c.status.as_str() {
            "ahead" | "identical" => Some(true),
            "behind" | "diverged" => Some(false),
            _ => None,
        }
    }
}
