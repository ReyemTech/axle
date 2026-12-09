//! The GitHub adapter. This is the only place GitHub's HTTP details live; the engine's
//! neutral types never name them.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;

use super::forge::{Capabilities, Forge, KnownHead, KnownHeads, ObserveError, RepoObservation};
use super::model::{ForgeKind, ForgeRepo, PrSnapshot};
use crate::clock::Clock;
use crate::delivery::github::api::PrFile;
use crate::delivery::github::credentials::GithubCredentials;
use crate::delivery::links::RepoRef;
use crate::delivery::patch::{self, FilePatch};

mod map;
mod query;
pub mod transport;

#[doc(hidden)]
pub use query::{ONE_PR_QUERY, OPEN_PRS_QUERY};

use transport::Transport;

/// How one `GithubForge` talks to GitHub.
#[derive(Debug, Clone)]
pub struct GithubForgeOptions {
    /// Requests in flight at once on this credential.
    pub concurrency: usize,
    /// The share of the remaining rate budget the engine may spend per window; `None` is
    /// no cap.
    pub budget_percent: Option<u8>,
    /// A label for the credential (`env:AXL_GITHUB_TOKEN`), never token text.
    pub credential_label: String,
}

/// The GitHub adapter. DE 1/8 has one read credential per scope, so one forge is one
/// transport.
pub struct GithubForge {
    transport: Transport,
    host: String,
    label: String,
    clock: Arc<dyn Clock>,
}

impl GithubForge {
    pub fn new(
        api_url: String,
        read: Arc<dyn GithubCredentials>,
        clock: Arc<dyn Clock>,
        opts: GithubForgeOptions,
    ) -> Self {
        let host = github_host(&api_url);
        let transport = Transport::new(
            api_url,
            read,
            clock.clone(),
            opts.concurrency,
            opts.budget_percent,
        );
        Self {
            transport,
            host,
            label: opts.credential_label,
            clock,
        }
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// The host this forge's repositories carry.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The label of the credential this forge reads with.
    pub fn credential_label(&self) -> &str {
        &self.label
    }
}

/// Pages of a pull request's files read before the patch is called unknown (3 000 files).
const MAX_FILE_PAGES: u32 = 30;

/// The part of `GET /repos/{o}/{r}/pulls/{n}` the head check reads.
#[derive(Deserialize)]
struct PrHead {
    head: PrHeadRef,
}

#[derive(Deserialize)]
struct PrHeadRef {
    sha: String,
}

impl GithubForge {
    fn repo_ref(repo: &ForgeRepo) -> Result<RepoRef, ObserveError> {
        RepoRef::parse(&repo.path).ok_or(ObserveError::NotFound)
    }

    /// The patch hash of `number` at `head_sha`, read from its files; `None` when any
    /// file's patch is unknown, the list is longer than we read, or the head is no longer
    /// `head_sha` once the files are read (a push before or during the read would hash
    /// another head's files).
    async fn fetch_patch_hash(
        &self,
        r: &RepoRef,
        number: i64,
        head_sha: &str,
    ) -> Result<Option<String>, ObserveError> {
        let Some(hash) = self.read_files_hash(r, number).await? else {
            return Ok(None);
        };
        let path = format!("/repos/{}/{}/pulls/{number}", r.owner, r.name);
        let (pr, _): (PrHead, _) = self.transport.rest_get(r, &path).await?;
        Ok((pr.head.sha == head_sha).then_some(hash))
    }

    /// The patch hash of `number`'s files as GitHub lists them now.
    async fn read_files_hash(
        &self,
        r: &RepoRef,
        number: i64,
    ) -> Result<Option<String>, ObserveError> {
        let mut digests = Vec::new();
        let mut page = 1;
        for _ in 0..MAX_FILE_PAGES {
            let path = format!(
                "/repos/{}/{}/pulls/{number}/files?per_page=100&page={page}",
                r.owner, r.name
            );
            let (files, next): (Vec<PrFile>, _) = self.transport.rest_get(r, &path).await?;
            digests.extend(files.iter().map(|f| {
                patch::file_digest(&FilePatch {
                    filename: &f.filename,
                    previous_filename: f.previous_filename.as_deref(),
                    status: f.status.as_deref(),
                    patch: f.patch.as_deref(),
                })
            }));
            match next {
                Some(n) => page = n,
                None => return Ok(patch::patch_hash(&digests)),
            }
        }
        Ok(None)
    }

    /// Open PRs read the files when their head moved; others carry what is known.
    async fn snapshot(
        &self,
        r: &RepoRef,
        repo: &ForgeRepo,
        pr: &query::GqlPr,
        default_branch: Option<&str>,
        known: Option<&KnownHead>,
    ) -> Result<PrSnapshot, ObserveError> {
        let carried = known.and_then(|k| k.patch_hash.clone());
        let hash = if pr.state == "OPEN" && known.is_none_or(|k| k.head_sha != pr.head_ref_oid) {
            self.fetch_patch_hash(r, pr.number, &pr.head_ref_oid)
                .await?
        } else {
            carried
        };
        Ok(map::to_snapshot(
            repo,
            pr,
            default_branch,
            hash,
            self.clock.now(),
            &self.label,
        ))
    }
}

#[async_trait]
impl Forge for GithubForge {
    fn kind(&self) -> ForgeKind {
        ForgeKind::Github
    }

    fn host(&self) -> &str {
        &self.host
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            batch_observe: true,
            required_checks: true,
            review_threads: true,
            exact_merge_method: false,
        }
    }

    async fn observe_repo(
        &self,
        repo: &ForgeRepo,
        known: &KnownHeads,
    ) -> Result<RepoObservation, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let mut snapshots = Vec::new();
        let mut cursor: Option<String> = None;
        let mut truncated = false;
        for page in 1..=query::MAX_PAGES {
            let data: query::OpenData = self
                .transport
                .graphql(
                    &r,
                    query::OPEN_PRS_QUERY,
                    json!({"owner": r.owner, "name": r.name,
                           "first": query::PR_PAGE, "after": cursor}),
                )
                .await?;
            let repo_data = data.repository.ok_or(ObserveError::NotFound)?;
            let default_branch = repo_data.default_branch_ref.map(|b| b.name);
            let prs = repo_data.pull_requests;
            for pr in prs.nodes.iter().flatten() {
                snapshots.push(
                    self.snapshot(
                        &r,
                        repo,
                        pr,
                        default_branch.as_deref(),
                        known.get(&pr.number),
                    )
                    .await?,
                );
            }
            if !prs.page_info.has_next_page {
                break;
            }
            if page == query::MAX_PAGES {
                truncated = true;
            }
            cursor = prs.page_info.end_cursor;
        }
        Ok(RepoObservation {
            snapshots,
            truncated,
        })
    }

    async fn observe_one(
        &self,
        repo: &ForgeRepo,
        number: i64,
        known: Option<&KnownHead>,
    ) -> Result<Option<PrSnapshot>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let data: query::OneData = self
            .transport
            .graphql(
                &r,
                query::ONE_PR_QUERY,
                json!({"owner": r.owner, "name": r.name, "n": number}),
            )
            .await?;
        let repo_data = data.repository.ok_or(ObserveError::NotFound)?;
        let default_branch = repo_data.default_branch_ref.map(|b| b.name);
        match repo_data.pull_request {
            None => Ok(None),
            Some(pr) => Ok(Some(
                self.snapshot(&r, repo, &pr, default_branch.as_deref(), known)
                    .await?,
            )),
        }
    }
}

/// `github.com` for `https://api.github.com`; the host for a GHES base ending in `/api/v3`;
/// the URL's host (with its port) otherwise, so a loopback stub keeps its port.
pub fn github_host(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    let Ok(url) = reqwest::Url::parse(base) else {
        return base.to_string();
    };
    let host = url.host_str().unwrap_or_default();
    if host == "api.github.com" {
        return "github.com".to_string();
    }
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_host_from_api_url() {
        assert_eq!(github_host("https://api.github.com"), "github.com");
        assert_eq!(github_host("https://api.github.com/"), "github.com");
        assert_eq!(github_host("https://ghe.acme.io/api/v3"), "ghe.acme.io");
        assert_eq!(github_host("http://127.0.0.1:9000"), "127.0.0.1:9000");
    }
}
