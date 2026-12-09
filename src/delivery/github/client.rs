//! Conditional GETs to the GitHub REST API, with the rate-limit reading and our own error
//! words. The token goes only to `AXL_GITHUB_API_URL`, in the `Authorization` header, for a
//! repo path Axle built from a project key; redirects are not followed, so it never goes
//! anywhere else. No error carries reqwest's error (which can hold a URL) or the token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, ETAG, HeaderMap, IF_NONE_MATCH, LINK, USER_AGENT};
use serde::de::DeserializeOwned;
use time::OffsetDateTime;

use super::api::{
    AsyncMergeResponse, BranchRule, CompareResult, DISABLE_PULL_REQUEST_AUTO_MERGE,
    ENABLE_PULL_REQUEST_AUTO_MERGE, ENQUEUE_PULL_REQUEST, GATE_CONTEXT, GqlEnqueueResponse,
    GqlError, GqlMergeQueueEntryResponse, GqlMergeQueueResponse, GqlMutationResponse, GqlPull,
    GqlResponse, GqlThreads, GqlThreadsResponse, MERGE_QUEUE_ENTRY_QUERY, MERGE_QUEUE_QUERY,
    MergeQueueEntry, MergeResult, PR_NODE_QUERY, REVIEW_STATE_QUERY, REVIEW_STATE_QUERY_GHES,
    REVIEW_THREADS_QUERY, RequiredStatusChecks, UPDATE_PULL_REQUEST_BRANCH,
};
use super::credentials::{GithubCredentials, TokenPurpose};
use crate::clock::Clock;
use crate::delivery::links::RepoRef;
pub use crate::domain::MergeMethod;
use crate::store::Store;

/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// A rate limit without a usable reset time pauses this long.
const DEFAULT_PAUSE: time::Duration = time::Duration::minutes(1);
/// Task pages refresh more often than this; cache successful queue-state reads briefly so
/// rendering and htmx refreshes do not spend one GraphQL request each.
const MERGE_QUEUE_CACHE_TTL: time::Duration = time::Duration::seconds(30);
/// Bound retained entries even when a server observes many short-lived pull requests.
const MERGE_QUEUE_CACHE_MAX_ENTRIES: usize = 1024;

/// What a conditional GET found.
#[derive(Debug)]
pub enum Fetched<T> {
    /// A `200`: the body, the ETag to commit once the result is applied, its cache key, and
    /// the next page GitHub's `Link` header names (`rel="next"`), if any.
    Fresh {
        body: T,
        etag: Option<String>,
        key: String,
        next_page: Option<u32>,
    },
    /// A `304`: nothing changed since the stored ETag.
    NotModified,
}

/// GitHub's budget as last reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RateInfo {
    /// `x-ratelimit-remaining`.
    pub remaining: Option<u32>,
    /// `x-ratelimit-reset`.
    pub reset: Option<OffsetDateTime>,
    /// `github-authentication-token-expiration` (fine-grained and classic tokens with an
    /// expiry).
    pub token_expires: Option<OffsetDateTime>,
}

/// A failed GitHub request, in our own words. Nothing here holds the token or a URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GhError {
    #[error("GitHub token missing")]
    NoToken,
    #[error("GitHub credentials are unavailable")]
    Credentials,
    #[error("GitHub token rejected")]
    Unauthorized,
    #[error("GitHub: no access to the repository")]
    NotFound,
    #[error("GitHub rate limited until {}", hhmm(*.until))]
    RateLimited { until: OffsetDateTime },
    #[error("GitHub secondary rate limit")]
    Secondary,
    #[error("GitHub server error {0}")]
    Server(u16),
    #[error("GitHub answered {0}")]
    Unexpected(u16),
    #[error("GitHub unreachable")]
    Unreachable,
    #[error("GitHub sent a response Axle could not read")]
    Decode,
    #[error("GitHub GraphQL query failed")]
    Graphql,
    #[error("storage error: {0}")]
    Store(String),
}

/// The current status returned by GitHub's asynchronous merge API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsyncMergeResult {
    Merged {
        sha: Option<String>,
    },
    Enqueued {
        state: Option<String>,
        position: Option<i64>,
    },
    /// Accepted request identity. Options can be absent on result reads, but `merge_async`
    /// always supplies the accepted or attempted fallback values before returning.
    Pending {
        uuid: String,
        merge_method: Option<MergeMethod>,
        expected_head_sha: Option<String>,
    },
    Failed {
        message: String,
    },
}

impl MergeMethod {
    /// Candidate methods in preference order (merge commit, then squash, then rebase): those
    /// the repository allows, plus methods GitHub did not report, never one it says is off.
    pub fn candidates(repo: &super::api::Repository) -> Vec<Self> {
        [
            (repo.allow_merge_commit, Self::Merge),
            (repo.allow_squash_merge, Self::Squash),
            (repo.allow_rebase_merge, Self::Rebase),
        ]
        .into_iter()
        .filter(|(allowed, _)| *allowed != Some(false))
        .map(|(_, m)| m)
        .collect()
    }
}

/// Why GitHub did not merge, in our own words (GitHub's message is not passed on).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MergeRefused {
    #[error("no merge token is configured (AXL_GITHUB_MERGE_TOKEN)")]
    NoMergeToken,
    #[error("GitHub refused the merge: the pull request cannot be merged as it stands")]
    NotMergeable,
    #[error("GitHub refused the merge (409): the pull request's head moved since Axle read it")]
    HeadMoved,
    #[error("GitHub refused the merge (422): it did not accept the request")]
    Invalid,
    /// GitHub's structured validation response explicitly rejected `merge_method`.
    #[error("GitHub refused the selected merge method")]
    MethodNotAllowed,
    #[error("GitHub says the base branch requires its merge queue")]
    QueueRequired,
    #[error("GitHub did not add the pull request to its merge queue")]
    QueueRefused,
    #[error("GitHub refused the merge (403): the merge token may not merge in this repository")]
    Forbidden,
    /// Branch protection or a push restriction keeps the merge token out.
    #[error("GitHub refused the merge: branch protection does not let the merge token merge here")]
    Protected,
    #[error("GitHub: no access to the repository or pull request")]
    NoAccess,
    #[error("{0}")]
    Gh(GhError),
}

/// Why GitHub did not update a branch or turn its auto-merge on, in our own words.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BranchRefused {
    #[error("no merge token is configured (AXL_GITHUB_MERGE_TOKEN)")]
    NoMergeToken,
    /// The merge token may not do this here (a `403`, branch protection, a push
    /// restriction): why, in our words.
    #[error("{0}")]
    Denied(&'static str),
    #[error("the branch conflicts with its base")]
    Conflict,
    #[error("the pull request's head moved since Axle read it")]
    HeadMoved,
    #[error("GitHub did not accept the request")]
    Refused,
    #[error("{0}")]
    Gh(GhError),
}

/// How `updatePullRequestBranch` brings a branch up to date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMethod {
    Rebase,
    Merge,
}

impl UpdateMethod {
    /// GraphQL's `PullRequestBranchUpdateMethod`.
    pub fn as_graphql(&self) -> &'static str {
        match self {
            Self::Rebase => "REBASE",
            Self::Merge => "MERGE",
        }
    }

    pub fn word(&self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::Merge => "merge",
        }
    }
}

/// `HH:MM` UTC, for error and banner words.
pub fn hhmm(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!("{:02}:{:02}", t.hour(), t.minute())
}

type MergeQueueCache = HashMap<(String, i64), (OffsetDateTime, Option<String>)>;

pub struct GithubClient {
    http: reqwest::Client,
    api_url: String,
    creds: Arc<dyn GithubCredentials>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    rate: Mutex<RateInfo>,
    merge_queue_cache: Mutex<MergeQueueCache>,
    /// Counts requests and keeps the rate reading (`axl_github_*`), when set.
    metrics: Option<Arc<crate::metrics::Metrics>>,
}

fn cache_merge_queue_state(
    cache: &mut MergeQueueCache,
    key: (String, i64),
    checked_at: OffsetDateTime,
    state: Option<String>,
    max_entries: usize,
) {
    cache.retain(|_, (cached_at, _)| {
        *cached_at <= checked_at && checked_at - *cached_at < MERGE_QUEUE_CACHE_TTL
    });
    if !cache.contains_key(&key)
        && cache.len() >= max_entries
        && let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, (cached_at, _))| *cached_at)
            .map(|(cached_key, _)| (*cached_key).clone())
    {
        cache.remove(&oldest_key);
    }
    cache.insert(key, (checked_at, state));
}

fn cached_merge_queue_state(
    cache: &MergeQueueCache,
    key: &(String, i64),
    now: OffsetDateTime,
) -> Option<Option<String>> {
    let (checked_at, state) = cache.get(key)?;
    (*checked_at <= now && now - *checked_at < MERGE_QUEUE_CACHE_TTL).then(|| state.clone())
}

/// Whether `s` is a plain repo path segment (GitHub owners and names use only these).
fn plain_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl GithubClient {
    pub fn new(
        api_url: String,
        creds: Arc<dyn GithubCredentials>,
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("the HTTP client builds");
        Self {
            http,
            api_url: api_url.trim_end_matches('/').to_string(),
            creds,
            store,
            clock,
            rate: Mutex::new(RateInfo::default()),
            merge_queue_cache: Mutex::new(HashMap::new()),
            metrics: None,
        }
    }

    /// Whether this client targets GitHub Enterprise Server's REST API base.
    pub fn is_github_enterprise_server(&self) -> bool {
        self.api_url.trim_end_matches('/').ends_with("/api/v3")
    }

    /// Counts requests in `metrics` and reports the rate reading there.
    pub fn with_metrics(mut self, metrics: Arc<crate::metrics::Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    fn count(&self, result: crate::metrics::GithubResult) {
        if let Some(m) = &self.metrics {
            m.github_request(result);
        }
    }

    /// The budget GitHub last reported.
    pub fn rate(&self) -> RateInfo {
        *self.rate.lock().expect("rate lock")
    }

    /// A conditional `GET /repos/{owner}/{name}{path_and_query}`. The stored ETag for the
    /// same request goes in `If-None-Match`; a fresh ETag is not stored here (see
    /// `commit_etag`), so a crash between fetch and apply reads the result again.
    pub async fn get<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
    ) -> Result<Fetched<T>, GhError> {
        self.fetch(repo, path_and_query, true, TokenPurpose::Read)
            .await
    }

    /// `get` without `If-None-Match`: the body even when nothing changed (for one half of a
    /// pair of reads whose other half changed).
    pub async fn get_fresh<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
    ) -> Result<Fetched<T>, GhError> {
        self.fetch(repo, path_and_query, false, TokenPurpose::Read)
            .await
    }

    /// `get_fresh` with the merge token: repository settings a read-only token may not be
    /// shown (the allowed merge methods).
    pub async fn get_fresh_for_merge<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
    ) -> Result<Fetched<T>, GhError> {
        self.fetch(repo, path_and_query, false, TokenPurpose::Merge)
            .await
    }

    /// Whether a new parent head descends from its previous head. `ahead` means the old tip
    /// is still in history; `behind` or `diverged` means the branch was rewritten.
    pub async fn compare(
        &self,
        repo: &RepoRef,
        old_head: &str,
        new_head: &str,
    ) -> Result<CompareResult, GhError> {
        if !sha_segment(old_head) || !sha_segment(new_head) {
            return Err(GhError::NotFound);
        }
        match self
            .get_fresh::<CompareResult>(repo, &format!("/compare/{old_head}...{new_head}"))
            .await?
        {
            Fetched::Fresh { body, .. } => Ok(body),
            Fetched::NotModified => Err(GhError::Unexpected(304)),
        }
    }

    /// Change a PR's base with the write-capable credential. `base` is JSON data, never part
    /// of the URL; redirects are disabled on the shared client.
    pub async fn retarget(&self, repo: &RepoRef, number: i64, base: &str) -> Result<(), GhError> {
        if !plain_segment(&repo.owner)
            || !plain_segment(&repo.name)
            || number <= 0
            || base.is_empty()
            || base.chars().count() > 255
        {
            return Err(GhError::NotFound);
        }
        let token = self
            .creds
            .token_for(repo, TokenPurpose::Merge)
            .await
            .map_err(|_| GhError::Credentials)?
            .ok_or(GhError::NoToken)?;
        let path = format!("/repos/{}/{}/pulls/{number}", repo.owner, repo.name);
        let req = self
            .http
            .patch(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({ "base": base }));
        drop(token);
        let resp = req.send().await.map_err(|_| GhError::Unreachable)?;
        self.read_rate(resp.headers());
        if resp.status().is_success() {
            return Ok(());
        }
        Err(classify(resp.status(), resp.headers(), self.clock.now()))
    }

    /// Comment on a PR's conversation (`POST /repos/{o}/{r}/issues/{n}/comments`) with the
    /// write-capable credential: Axle's `@codex review` requests and its review-cap note.
    /// `body` is JSON data, never part of the URL.
    pub async fn post_comment(
        &self,
        repo: &RepoRef,
        number: i64,
        body: &str,
    ) -> Result<(), GhError> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) || number <= 0 {
            return Err(GhError::NotFound);
        }
        let token = self
            .creds
            .token_for(repo, TokenPurpose::Merge)
            .await
            .map_err(|_| GhError::Credentials)?
            .ok_or(GhError::NoToken)?;
        let path = format!(
            "/repos/{}/{}/issues/{number}/comments",
            repo.owner, repo.name
        );
        let req = self
            .http
            .post(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({ "body": body }));
        drop(token);
        let resp = req.send().await.map_err(|_| GhError::Unreachable)?;
        self.read_rate(resp.headers());
        if resp.status().is_success() {
            self.count(crate::metrics::GithubResult::Sent);
            return Ok(());
        }
        Err(classify(resp.status(), resp.headers(), self.clock.now()))
    }

    /// Number of parents on GitHub's recorded merge commit: more than one is a merge commit,
    /// one (or unavailable) is a squash or rebase merge.
    pub async fn merge_parent_count(
        &self,
        repo: &RepoRef,
        merge_sha: &str,
    ) -> Result<usize, GhError> {
        if !sha_segment(merge_sha) {
            return Err(GhError::NotFound);
        }
        let response: serde_json::Value = self
            .get_fresh(repo, &format!("/commits/{merge_sha}"))
            .await
            .and_then(|fetched| match fetched {
                Fetched::Fresh { body, .. } => Ok(body),
                Fetched::NotModified => Err(GhError::Unexpected(304)),
            })?;
        Ok(response
            .get("parents")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len))
    }

    async fn fetch<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
        conditional: bool,
        purpose: TokenPurpose,
    ) -> Result<Fetched<T>, GhError> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        let token = self
            .creds
            .token_for(repo, purpose)
            .await
            .map_err(|_| GhError::Credentials)?
            .ok_or(GhError::NoToken)?;
        let path = format!("/repos/{}/{}{}", repo.owner, repo.name, path_and_query);
        let key = format!("GET {path}");
        let etag = if conditional {
            self.store
                .get_etag(&key)
                .await
                .map_err(|e| GhError::Store(e.to_string()))?
        } else {
            None
        };
        let mut req = self
            .http
            .get(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()));
        if let Some(etag) = &etag {
            req = req.header(IF_NONE_MATCH, etag);
        }
        drop(token);
        let resp = req.send().await.map_err(|_| GhError::Unreachable)?;
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        if status == StatusCode::NOT_MODIFIED {
            self.count(crate::metrics::GithubResult::NotModified);
            return Ok(Fetched::NotModified);
        }
        self.count(crate::metrics::GithubResult::Sent);
        if !status.is_success() {
            return Err(classify(status, resp.headers(), now));
        }
        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let next_page = resp
            .headers()
            .get(LINK)
            .and_then(|v| v.to_str().ok())
            .and_then(next_page);
        let bytes = resp.bytes().await.map_err(|_| GhError::Unreachable)?;
        let body = serde_json::from_slice(&bytes).map_err(|_| GhError::Decode)?;
        Ok(Fetched::Fresh {
            body,
            etag,
            key,
            next_page,
        })
    }

    /// The review state of PR `number` (`REVIEW_STATE_QUERY`, one GraphQL `POST` with the
    /// read token): head, author, reviews and their commits, the conversation and the first
    /// 100 review threads (`pr_review_threads` reads the rest). `None` when GitHub shows no
    /// such PR.
    pub async fn pr_review_state(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Option<GqlPull>, GhError> {
        let body: GqlResponse = self
            .graphql(
                repo,
                TokenPurpose::Read,
                if self.is_github_enterprise_server() {
                    REVIEW_STATE_QUERY_GHES
                } else {
                    REVIEW_STATE_QUERY
                },
                serde_json::json!({ "owner": repo.owner, "name": repo.name, "number": number }),
            )
            .await?;
        Ok(body.data.and_then(|d| d.repository).and_then(|r| {
            r.pull_request.map(|mut p| {
                p.repo = r.merge;
                p
            })
        }))
    }

    /// The page of PR `number`'s review threads after cursor `after`
    /// (`REVIEW_THREADS_QUERY`), as `pr_review_state` reads them.
    pub async fn pr_review_threads(
        &self,
        repo: &RepoRef,
        number: i64,
        after: &str,
    ) -> Result<Option<GqlThreads>, GhError> {
        let body: GqlThreadsResponse = self
            .graphql(
                repo,
                TokenPurpose::Read,
                REVIEW_THREADS_QUERY,
                serde_json::json!({
                    "owner": repo.owner, "name": repo.name, "number": number, "after": after,
                }),
            )
            .await?;
        Ok(body
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.pull_request)
            .map(|p| p.review_threads))
    }

    /// The current state of PR `number`'s merge-queue entry, when it has one.
    pub async fn pr_merge_queue_state(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Option<String>, GhError> {
        let key = (format!("{}/{}", repo.owner, repo.name), number);
        let now = self.clock.now();
        let cached = self
            .merge_queue_cache
            .lock()
            .ok()
            .and_then(|cache| cached_merge_queue_state(&cache, &key, now));
        if let Some(state) = cached {
            return Ok(state);
        }
        let body: GqlMergeQueueEntryResponse = self
            .graphql(
                repo,
                TokenPurpose::Read,
                MERGE_QUEUE_ENTRY_QUERY,
                serde_json::json!({ "owner": repo.owner, "name": repo.name, "number": number }),
            )
            .await?;
        if !body.errors.is_empty() {
            return Err(GhError::Graphql);
        }
        let Some(data) = body.data else {
            return Err(GhError::Graphql);
        };
        let state = data
            .repository
            .and_then(|r| r.pull_request)
            .and_then(|p| p.merge_queue_entry)
            .map(|e| e.state);
        if let Ok(mut cache) = self.merge_queue_cache.lock() {
            cache_merge_queue_state(
                &mut cache,
                key,
                now,
                state.clone(),
                MERGE_QUEUE_CACHE_MAX_ENTRIES,
            );
        }
        Ok(state)
    }

    /// Whether `branch` in `repo` has a merge queue, as required by the GHES merge fallback.
    pub async fn has_merge_queue(&self, repo: &RepoRef, branch: &str) -> Result<bool, GhError> {
        let body: GqlMergeQueueResponse = self
            .graphql(
                repo,
                TokenPurpose::Read,
                MERGE_QUEUE_QUERY,
                serde_json::json!({ "owner": repo.owner, "name": repo.name, "branch": branch }),
            )
            .await?;
        if !body.errors.is_empty() {
            return Err(GhError::Graphql);
        }
        let Some(repository) = body.data.and_then(|data| data.repository) else {
            return Err(GhError::Graphql);
        };
        Ok(repository.merge_queue.is_some())
    }

    /// Add PR `node_id` to the merge queue only if its head still matches `expected_head_oid`.
    pub async fn enqueue(
        &self,
        repo: &RepoRef,
        node_id: &str,
        expected_head_oid: &str,
    ) -> Result<MergeQueueEntry, MergeRefused> {
        if node_id.is_empty() {
            return Err(MergeRefused::QueueRefused);
        }
        if !self.can_merge(repo).await {
            return Err(MergeRefused::NoMergeToken);
        }
        let body: GqlEnqueueResponse = self
            .graphql(
                repo,
                TokenPurpose::Merge,
                ENQUEUE_PULL_REQUEST,
                serde_json::json!({ "id": node_id, "head": expected_head_oid }),
            )
            .await
            .map_err(|error| match error {
                GhError::NotFound => MergeRefused::NoAccess,
                other => MergeRefused::Gh(other),
            })?;
        if !body.errors.is_empty() {
            return Err(enqueue_refusal(&body.errors));
        }
        body.data
            .and_then(|data| data.enqueue_pull_request)
            .and_then(|payload| payload.merge_queue_entry)
            .ok_or(MergeRefused::QueueRefused)
    }

    /// `PUT /repos/{o}/{r}/pulls/{number}/merge-async`. On GHES, whose REST API is served
    /// from `/api/v3` and whose current API docs do not expose the async route, use the
    /// synchronous REST endpoint. A 404/405 from an async request is never treated as proof
    /// that the endpoint is unsupported. Return the accepted UUID before polling so the caller
    /// can save it even if the result check fails or the server restarts.
    pub async fn merge_async(
        &self,
        repo: &RepoRef,
        number: i64,
        sha: &str,
        method: MergeMethod,
    ) -> Result<AsyncMergeResult, MergeRefused> {
        if self.is_github_enterprise_server() {
            let merged = self.merge_sync(repo, number, sha, method).await?;
            return if merged.merged {
                Ok(AsyncMergeResult::Merged { sha: merged.sha })
            } else {
                Ok(AsyncMergeResult::Failed {
                    message: "GitHub did not merge the pull request".into(),
                })
            };
        }
        let token = self.merge_token(repo).await?;
        let path = format!(
            "/repos/{}/{}/pulls/{number}/merge-async",
            repo.owner, repo.name
        );
        let req = self
            .http
            .put(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({
                "sha": sha,
                "merge_method": method.as_str(),
                "merge_action": "default"
            }));
        drop(token);
        let resp = req
            .send()
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        let headers = resp.headers().clone();
        if matches!(status.as_u16(), 200 | 202 | 409) {
            let response = read_json::<AsyncMergeResponse>(resp).await?;
            if status.as_u16() == 200 {
                return parse_async_merge(response, None);
            }
            let uuid = response.uuid.or(response.details.uuid.clone());
            let Some(uuid) = uuid else {
                return Err(MergeRefused::Gh(GhError::Decode));
            };
            if !valid_uuid(&uuid) {
                return Err(MergeRefused::Gh(GhError::Decode));
            }
            let merge_method = match response.details.merge_method {
                Some(value) => Some(
                    value
                        .parse::<MergeMethod>()
                        .map_err(|_| MergeRefused::Gh(GhError::Decode))?,
                ),
                None if status.as_u16() == 409 => {
                    return Err(MergeRefused::Gh(GhError::Decode));
                }
                None => Some(method),
            };
            let expected_head_sha = match response.details.expected_head_sha {
                Some(value) if valid_sha(&value) => Some(value),
                Some(_) => return Err(MergeRefused::Gh(GhError::Decode)),
                None if status.as_u16() == 409 => {
                    return Err(MergeRefused::Gh(GhError::Decode));
                }
                None => Some(sha.to_owned()),
            };
            return Ok(AsyncMergeResult::Pending {
                uuid,
                merge_method,
                expected_head_sha,
            });
        }
        let code = status.as_u16();
        let body = if matches!(code, 400 | 405 | 422) {
            resp.bytes().await.ok()
        } else {
            None
        };
        let method_rejected = body
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
            .and_then(|value| {
                value
                    .get("errors")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
            })
            .is_some_and(|errors| {
                errors.iter().any(|error| {
                    error.get("field").and_then(serde_json::Value::as_str) == Some("merge_method")
                })
            });
        if method_rejected {
            return Err(MergeRefused::MethodNotAllowed);
        }
        let protected = body
            .as_deref()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
            .and_then(|value| value.get("message")?.as_str().map(str::to_lowercase))
            .is_some_and(|m| m.contains("protected branch") || m.contains("not authorized"));
        if protected {
            return Err(MergeRefused::Protected);
        }
        Err(match code {
            400 => MergeRefused::NotMergeable,
            405 => MergeRefused::NotMergeable,
            403 if !headers
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v.as_bytes() == b"0") =>
            {
                MergeRefused::Forbidden
            }
            404 => MergeRefused::NoAccess,
            422 => MergeRefused::Invalid,
            _ => MergeRefused::Gh(classify(status, &headers, now)),
        })
    }

    /// Poll one result immediately after a `202` or existing-request `409` response. If it
    /// remains pending, the UUID is returned to the caller; the UI request never waits on a
    /// background merge indefinitely.
    pub async fn async_merge_result(
        &self,
        repo: &RepoRef,
        number: i64,
        uuid: &str,
    ) -> Result<AsyncMergeResult, MergeRefused> {
        if !valid_uuid(uuid) {
            return Err(MergeRefused::Gh(GhError::Decode));
        }
        let token = self.merge_token(repo).await?;
        let path = format!(
            "/repos/{}/{}/pulls/{number}/merge-async/{uuid}",
            repo.owner, repo.name
        );
        let resp = self
            .http
            .get(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .send()
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
        drop(token);
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        if !status.is_success() {
            return Err(MergeRefused::Gh(classify(status, resp.headers(), now)));
        }
        parse_async_merge(read_json::<AsyncMergeResponse>(resp).await?, Some(uuid))
    }

    async fn merge_token(
        &self,
        repo: &RepoRef,
    ) -> Result<super::credentials::SecretToken, MergeRefused> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(MergeRefused::NoAccess);
        }
        self.creds
            .token_for(repo, TokenPurpose::Merge)
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Credentials))?
            .ok_or(MergeRefused::NoMergeToken)
    }

    /// One GraphQL `POST` with `purpose`'s token for `repo`. GraphQL has its own rate budget,
    /// so its rate headers are not read into `rate`; a failed status is classified as for a
    /// GET.
    async fn graphql<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<T, GhError> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        let token = self
            .creds
            .token_for(repo, purpose)
            .await
            .map_err(|_| GhError::Credentials)?
            .ok_or(GhError::NoToken)?;
        let req = self
            .http
            .post(graphql_url(&self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({ "query": query, "variables": variables }));
        drop(token);
        let resp = req.send().await.map_err(|_| GhError::Unreachable)?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        let status = resp.status();
        if !status.is_success() {
            return Err(classify(status, resp.headers(), now));
        }
        let bytes = resp.bytes().await.map_err(|_| GhError::Unreachable)?;
        serde_json::from_slice(&bytes).map_err(|_| GhError::Decode)
    }

    /// `updatePullRequestBranch` with the merge token: brings PR `node_id` up to date with its
    /// base by `method`, only while its head is `head`. Nothing is retried.
    pub async fn update_branch(
        &self,
        repo: &RepoRef,
        node_id: &str,
        head: &str,
        method: UpdateMethod,
    ) -> Result<(), BranchRefused> {
        self.mutate(
            repo,
            UPDATE_PULL_REQUEST_BRANCH,
            serde_json::json!({ "id": node_id, "head": head, "method": method.as_graphql() }),
        )
        .await
    }

    /// `enablePullRequestAutoMerge` with the merge token: GitHub merges PR `node_id` by
    /// `method` once its required checks pass, only while its head is `head`.
    pub async fn enable_auto_merge(
        &self,
        repo: &RepoRef,
        node_id: &str,
        head: &str,
        method: MergeMethod,
    ) -> Result<(), BranchRefused> {
        let method = match method {
            MergeMethod::Merge => "MERGE",
            MergeMethod::Squash => "SQUASH",
            MergeMethod::Rebase => "REBASE",
        };
        self.mutate(
            repo,
            ENABLE_PULL_REQUEST_AUTO_MERGE,
            serde_json::json!({ "id": node_id, "head": head, "method": method }),
        )
        .await
    }

    /// `disablePullRequestAutoMerge` with the merge token: GitHub's auto-merge off for PR
    /// `node_id`.
    pub async fn disable_auto_merge(
        &self,
        repo: &RepoRef,
        node_id: &str,
    ) -> Result<(), BranchRefused> {
        self.mutate(
            repo,
            DISABLE_PULL_REQUEST_AUTO_MERGE,
            serde_json::json!({ "id": node_id }),
        )
        .await
    }

    /// PR `number`'s node id (`None`: no such PR).
    pub async fn pr_node_id(&self, repo: &RepoRef, number: i64) -> Result<Option<String>, GhError> {
        let body: serde_json::Value = self
            .graphql(
                repo,
                TokenPurpose::Read,
                PR_NODE_QUERY,
                serde_json::json!({ "owner": repo.owner, "name": repo.name, "number": number }),
            )
            .await?;
        if body
            .get("errors")
            .is_some_and(|e| e.as_array().is_some_and(|a| !a.is_empty()))
        {
            return Err(GhError::Graphql);
        }
        Ok(body["data"]["repository"]["pullRequest"]["id"]
            .as_str()
            .map(str::to_string))
    }

    /// `POST /repos/{o}/{r}/statuses/{sha}` with the merge token: Axle's gate (`axle/gate`)
    /// on commit `sha` is `state` (`success`, `pending` or `failure`), with `description`
    /// (cut to GitHub's 140 characters).
    pub async fn post_gate_status(
        &self,
        repo: &RepoRef,
        sha: &str,
        state: &str,
        description: &str,
    ) -> Result<(), BranchRefused> {
        if sha.is_empty() || sha.len() > 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BranchRefused::Refused);
        }
        let token = self.merge_token(repo).await.map_err(|e| match e {
            MergeRefused::NoMergeToken => BranchRefused::NoMergeToken,
            MergeRefused::Gh(g) => BranchRefused::Gh(g),
            _ => BranchRefused::Gh(GhError::NotFound),
        })?;
        let description: String = description.chars().take(140).collect();
        let req = self
            .http
            .post(format!(
                "{}/repos/{}/{}/statuses/{sha}",
                self.api_url, repo.owner, repo.name
            ))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({
                "state": state, "context": GATE_CONTEXT, "description": description
            }));
        drop(token);
        let resp = req
            .send()
            .await
            .map_err(|_| BranchRefused::Gh(GhError::Unreachable))?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let limited = resp
            .headers()
            .get("x-ratelimit-remaining")
            .is_some_and(|v| v.as_bytes() == b"0");
        Err(match status.as_u16() {
            403 if !limited => BranchRefused::Denied("GitHub answered 403 (forbidden)"),
            _ => BranchRefused::Gh(classify(status, resp.headers(), now)),
        })
    }

    /// Whether `branch`'s rulesets require the `axle/gate` status check
    /// (`GET /repos/{o}/{r}/rules/branches/{branch}`).
    pub async fn ruleset_requires_gate(
        &self,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<bool, GhError> {
        let path = format!("/rules/branches/{}", encode_ref(branch));
        let rules: Vec<BranchRule> = match self.get_fresh(repo, &path).await? {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => return Err(GhError::Unexpected(304)),
        };
        Ok(rules_require_gate(&rules))
    }

    /// Whether `branch`'s classic protection requires the `axle/gate` status check
    /// (`GET /repos/{o}/{r}/branches/{b}/protection/required_status_checks`; a `404` is no
    /// such requirement). The merge token reads it, as a read-only token may not.
    pub async fn protection_requires_gate(
        &self,
        repo: &RepoRef,
        branch: &str,
    ) -> Result<bool, GhError> {
        let path = format!(
            "/branches/{}/protection/required_status_checks",
            encode_ref(branch)
        );
        let checks: RequiredStatusChecks = match self.get_fresh_for_merge(repo, &path).await {
            Ok(Fetched::Fresh { body, .. }) => body,
            Ok(Fetched::NotModified) => return Err(GhError::Unexpected(304)),
            Err(GhError::NotFound) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(checks.contexts.iter().any(|c| c == GATE_CONTEXT)
            || checks.checks.iter().any(|c| c.context == GATE_CONTEXT))
    }

    /// One GraphQL mutation with the merge token; GitHub's refusal comes back in our words.
    async fn mutate(
        &self,
        repo: &RepoRef,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<(), BranchRefused> {
        if variables["id"].as_str().is_none_or(str::is_empty) {
            return Err(BranchRefused::Refused);
        }
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(BranchRefused::Gh(GhError::NotFound));
        }
        let token = self
            .creds
            .token_for(repo, TokenPurpose::Merge)
            .await
            .map_err(|_| BranchRefused::Gh(GhError::Credentials))?
            .ok_or(BranchRefused::NoMergeToken)?;
        let req = self
            .http
            .post(graphql_url(&self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({ "query": query, "variables": variables }));
        drop(token);
        let resp = req
            .send()
            .await
            .map_err(|_| BranchRefused::Gh(GhError::Unreachable))?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        let status = resp.status();
        if !status.is_success() {
            let limited = resp
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v.as_bytes() == b"0")
                || resp.headers().contains_key("retry-after");
            return Err(match status.as_u16() {
                403 if !limited => BranchRefused::Denied("GitHub answered 403 (forbidden)"),
                _ => BranchRefused::Gh(classify(status, resp.headers(), now)),
            });
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| BranchRefused::Gh(GhError::Unreachable))?;
        let body: GqlMutationResponse =
            serde_json::from_slice(&bytes).map_err(|_| BranchRefused::Gh(GhError::Decode))?;
        if body.errors.is_empty() {
            Ok(())
        } else {
            Err(mutation_refusal(&body.errors))
        }
    }

    /// Whether a merge token is configured for `repo` (it is not checked against GitHub until
    /// a merge is sent).
    pub async fn can_merge(&self, repo: &RepoRef) -> bool {
        matches!(
            self.creds.token_for(repo, TokenPurpose::Merge).await,
            Ok(Some(_))
        )
    }

    /// `PUT /repos/{o}/{r}/pulls/{number}/merge` with the merge token, merging only while the
    /// head is still `sha`. Nothing is retried; a refusal comes back in our own words.
    pub async fn merge_sync(
        &self,
        repo: &RepoRef,
        number: i64,
        sha: &str,
        method: MergeMethod,
    ) -> Result<MergeResult, MergeRefused> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(MergeRefused::NoAccess);
        }
        let token = self
            .creds
            .token_for(repo, TokenPurpose::Merge)
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Credentials))?
            .ok_or(MergeRefused::NoMergeToken)?;
        let path = format!("/repos/{}/{}/pulls/{number}/merge", repo.owner, repo.name);
        let req = self
            .http
            .put(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({ "sha": sha, "merge_method": method.as_str() }));
        drop(token);
        let resp = req
            .send()
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        if status.is_success() {
            let bytes = resp
                .bytes()
                .await
                .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
            return serde_json::from_slice(&bytes).map_err(|_| MergeRefused::Gh(GhError::Decode));
        }
        let headers = resp.headers().clone();
        Err(match status.as_u16() {
            405 => {
                let body = resp.bytes().await.unwrap_or_default();
                let message = serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| value.get("message")?.as_str().map(str::to_lowercase))
                    .unwrap_or_default();
                if message.contains("merge queue") {
                    MergeRefused::QueueRequired
                } else if message.contains("protected branch") || message.contains("not authorized")
                {
                    MergeRefused::Protected
                } else {
                    MergeRefused::NotMergeable
                }
            }
            409 => MergeRefused::HeadMoved,
            422 => MergeRefused::Invalid,
            403 if !headers
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v.as_bytes() == b"0") =>
            {
                MergeRefused::Forbidden
            }
            404 => MergeRefused::NoAccess,
            _ => MergeRefused::Gh(classify(status, &headers, now)),
        })
    }

    /// Stores the ETag of a result the poller has applied.
    pub async fn commit_etag(&self, key: &str, etag: &str) -> Result<(), GhError> {
        self.store
            .put_etag(key, etag, self.clock.now())
            .await
            .map_err(|e| GhError::Store(e.to_string()))
    }

    fn read_rate(&self, headers: &HeaderMap) {
        let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let mut rate = self.rate.lock().expect("rate lock");
        if let Some(n) = text("x-ratelimit-remaining").and_then(|v| v.trim().parse().ok()) {
            rate.remaining = Some(n);
            if let Some(m) = &self.metrics {
                m.github_rate_remaining(n);
            }
        }
        if let Some(t) = text("x-ratelimit-reset").and_then(unix_time) {
            rate.reset = Some(t);
        }
        if let Some(t) = text("github-authentication-token-expiration").and_then(expiry_time) {
            rate.token_expires = Some(t);
        }
    }
}

async fn read_json<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, MergeRefused> {
    let bytes = response
        .bytes()
        .await
        .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
    serde_json::from_slice(&bytes).map_err(|_| MergeRefused::Gh(GhError::Decode))
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn valid_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether ruleset `rules` require the `axle/gate` status check.
pub fn rules_require_gate(rules: &[BranchRule]) -> bool {
    rules
        .iter()
        .filter(|r| r.kind == "required_status_checks")
        .filter_map(|r| {
            r.parameters
                .as_ref()?
                .get("required_status_checks")?
                .as_array()
        })
        .flatten()
        .any(|c| c.get("context").and_then(|c| c.as_str()) == Some(GATE_CONTEXT))
}

/// A branch name for a URL path: `/` kept, anything outside a plain ref character
/// percent-encoded.
fn encode_ref(branch: &str) -> String {
    branch
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A mutation's GraphQL errors in our words: the token's rights first, then a conflict, a
/// moved head, anything else.
pub fn mutation_refusal(errors: &[GqlError]) -> BranchRefused {
    let has = |needle: &str| {
        errors
            .iter()
            .any(|e| e.message.to_ascii_lowercase().contains(needle))
    };
    if has("protected branch") {
        BranchRefused::Denied("branch protection does not let it push to this branch")
    } else if errors
        .iter()
        .any(|e| e.kind.as_deref() == Some("FORBIDDEN"))
        || has("not authorized")
        || has("resource not accessible")
        || has("does not have permission")
    {
        BranchRefused::Denied("it is not authorized to do this in the repository")
    } else if has("conflict") {
        BranchRefused::Conflict
    } else if has("expected head") || has("head oid") || has("expectedheadoid") {
        BranchRefused::HeadMoved
    } else {
        BranchRefused::Refused
    }
}

/// Classify GraphQL enqueue errors using only stable codes and expected-head wording.
fn enqueue_refusal(errors: &[GqlError]) -> MergeRefused {
    if errors
        .iter()
        .any(|error| error.kind.as_deref() == Some("FORBIDDEN"))
    {
        return MergeRefused::Forbidden;
    }
    if errors
        .iter()
        .any(|error| error.kind.as_deref() == Some("NOT_FOUND"))
    {
        return MergeRefused::NoAccess;
    }
    if errors.iter().any(|error| {
        let message = error.message.to_ascii_lowercase();
        message.contains("expected head")
            || message.contains("head oid")
            || message.contains("expectedheadoid")
    }) {
        MergeRefused::HeadMoved
    } else {
        MergeRefused::QueueRefused
    }
}

fn parse_async_merge(
    response: AsyncMergeResponse,
    pending_uuid: Option<&str>,
) -> Result<AsyncMergeResult, MergeRefused> {
    let AsyncMergeResponse {
        status,
        details,
        uuid,
    } = response;
    match status.as_deref() {
        Some("merged") => Ok(AsyncMergeResult::Merged { sha: details.sha }),
        Some("enqueued") => Ok(AsyncMergeResult::Enqueued {
            state: details.state,
            position: details.position,
        }),
        Some("pending") => pending_uuid
            .map(str::to_owned)
            .or(uuid)
            .or(details.uuid)
            .filter(|uuid| valid_uuid(uuid))
            .map(|uuid| {
                let merge_method = details
                    .merge_method
                    .as_deref()
                    .map(str::parse::<MergeMethod>)
                    .transpose()
                    .map_err(|_| MergeRefused::Gh(GhError::Decode))?;
                let expected_head_sha = details
                    .expected_head_sha
                    .as_deref()
                    .filter(|sha| valid_sha(sha))
                    .map(str::to_owned);
                if details.expected_head_sha.is_some() && expected_head_sha.is_none() {
                    return Err(MergeRefused::Gh(GhError::Decode));
                }
                Ok(AsyncMergeResult::Pending {
                    uuid,
                    merge_method,
                    expected_head_sha,
                })
            })
            .transpose()?
            .ok_or(MergeRefused::Gh(GhError::Decode)),
        Some("failed") => Ok(AsyncMergeResult::Failed {
            message: details.message.unwrap_or_else(|| "merge failed".into()),
        }),
        _ => Err(MergeRefused::Gh(GhError::Decode)),
    }
}

fn sha_segment(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The GraphQL endpoint next to the REST base: `https://api.github.com/graphql`, and
/// `https://<host>/api/graphql` for a GitHub Enterprise base ending in `/api/v3`.
pub fn graphql_url(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    match base.strip_suffix("/api/v3") {
        Some(host) => format!("{host}/api/graphql"),
        None => format!("{base}/graphql"),
    }
}

/// The `page` of the `rel="next"` link in a `Link` header. Only the number is kept: GitHub's
/// links may name the repository by id, so the caller builds the next request from its own
/// path.
fn next_page(link: &str) -> Option<u32> {
    link.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        if !params.split(';').any(|p| p.trim() == "rel=\"next\"") {
            return None;
        }
        let url = url.trim().strip_prefix('<')?.strip_suffix('>')?;
        let (_, query) = url.split_once('?')?;
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix("page="))
            .and_then(|n| n.parse().ok())
    })
}

fn unix_time(v: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp(v.trim().parse().ok()?).ok()
}

/// `2026-12-31 00:00:00 UTC` or `2026-12-31 00:00:00 +0200`.
fn expiry_time(v: &str) -> Option<OffsetDateTime> {
    let v = v.trim();
    let date_time = time::PrimitiveDateTime::parse(
        v.get(..19)?,
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
    )
    .ok()?;
    let zone = v.get(19..).unwrap_or("").trim();
    let offset = if zone.is_empty() || zone.eq_ignore_ascii_case("UTC") {
        time::UtcOffset::UTC
    } else {
        time::UtcOffset::parse(
            zone,
            time::macros::format_description!("[offset_hour sign:mandatory][offset_minute]"),
        )
        .ok()?
    };
    Some(date_time.assume_offset(offset))
}

/// Our word for a failed status.
fn classify(status: StatusCode, headers: &HeaderMap, now: OffsetDateTime) -> GhError {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    match status.as_u16() {
        401 => GhError::Unauthorized,
        404 => GhError::NotFound,
        403 | 429 => {
            let exhausted = text("x-ratelimit-remaining").is_some_and(|v| v.trim() == "0");
            let retry_after = text("retry-after").and_then(|v| v.trim().parse::<i64>().ok());
            if exhausted {
                let until = text("x-ratelimit-reset")
                    .and_then(unix_time)
                    .unwrap_or(now + DEFAULT_PAUSE);
                GhError::RateLimited { until }
            } else if let Some(secs) = retry_after {
                GhError::RateLimited {
                    until: now + time::Duration::seconds(secs.max(1)),
                }
            } else {
                GhError::Secondary
            }
        }
        code @ 500..=599 => GhError::Server(code),
        code => GhError::Unexpected(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn mutation_refusals_in_our_words() {
        let err = |kind: Option<&str>, message: &str| {
            vec![GqlError {
                kind: kind.map(str::to_string),
                message: message.into(),
            }]
        };
        assert!(matches!(
            mutation_refusal(&err(
                None,
                "Protected branch update failed for refs/heads/x"
            )),
            BranchRefused::Denied(_)
        ));
        assert!(matches!(
            mutation_refusal(&err(Some("FORBIDDEN"), "nope")),
            BranchRefused::Denied(_)
        ));
        assert!(matches!(
            mutation_refusal(&err(None, "Resource not accessible by integration")),
            BranchRefused::Denied(_)
        ));
        assert_eq!(
            mutation_refusal(&err(None, "Merge conflict between base and head")),
            BranchRefused::Conflict
        );
        assert_eq!(
            mutation_refusal(&err(None, "Expected head oid does not match")),
            BranchRefused::HeadMoved
        );
        assert_eq!(
            mutation_refusal(&err(None, "Something else")),
            BranchRefused::Refused
        );
    }

    #[test]
    fn next_page_from_link() {
        let link = "<https://api.github.com/repositories/1/pulls/12/reviews?per_page=100&page=2>; \
                    rel=\"next\", <https://api.github.com/repositories/1/pulls/12/reviews?per_page=100&page=4>; \
                    rel=\"last\"";
        assert_eq!(next_page(link), Some(2));
        assert_eq!(
            next_page("<https://api.github.com/x?page=1>; rel=\"prev\""),
            None
        );
        assert_eq!(next_page("garbage"), None);
    }

    #[test]
    fn expiry_header_forms() {
        assert_eq!(
            expiry_time("2026-12-31 00:00:00 UTC"),
            Some(datetime!(2026-12-31 0:00 UTC))
        );
        assert_eq!(
            expiry_time("2026-12-31 02:00:00 +0200"),
            Some(datetime!(2026-12-31 0:00 UTC))
        );
        assert_eq!(expiry_time("soon"), None);
    }

    #[test]
    fn graphql_next_to_rest() {
        assert_eq!(
            graphql_url("https://api.github.com"),
            "https://api.github.com/graphql"
        );
        assert_eq!(
            graphql_url("https://ghe.example.com/api/v3"),
            "https://ghe.example.com/api/graphql"
        );
        assert_eq!(
            graphql_url("http://127.0.0.1:9000/"),
            "http://127.0.0.1:9000/graphql"
        );
    }

    #[test]
    fn segments_are_plain() {
        assert!(plain_segment("acme-co"));
        assert!(plain_segment("web.app_2"));
        assert!(!plain_segment(".."));
        assert!(!plain_segment("a?b"));
        assert!(!plain_segment(""));
    }

    #[test]
    fn error_words_have_no_detail() {
        let until = datetime!(2026-11-28 10:40 UTC);
        assert_eq!(
            GhError::RateLimited { until }.to_string(),
            "GitHub rate limited until 10:40"
        );
        assert_eq!(GhError::Unauthorized.to_string(), "GitHub token rejected");
    }

    #[test]
    fn merge_queue_cache_prunes_expired_and_evicts_oldest_at_capacity() {
        let now = datetime!(2026-11-28 10:40 UTC);
        let mut cache = HashMap::new();
        cache.insert(
            ("acme/web".into(), 1),
            (
                now - MERGE_QUEUE_CACHE_TTL - time::Duration::seconds(1),
                None,
            ),
        );
        cache_merge_queue_state(&mut cache, ("acme/web".into(), 2), now, None, 2);
        assert!(!cache.contains_key(&("acme/web".into(), 1)));

        cache_merge_queue_state(
            &mut cache,
            ("acme/web".into(), 3),
            now + time::Duration::seconds(1),
            None,
            2,
        );
        cache_merge_queue_state(
            &mut cache,
            ("acme/web".into(), 4),
            now + time::Duration::seconds(2),
            None,
            2,
        );
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains_key(&("acme/web".into(), 2)));
        assert!(cache.contains_key(&("acme/web".into(), 3)));
        assert!(cache.contains_key(&("acme/web".into(), 4)));
    }

    #[test]
    fn merge_queue_cache_rejects_future_dated_entries() {
        let now = datetime!(2026-11-28 10:40 UTC);
        let key = ("acme/web".into(), 1);
        let mut cache = HashMap::from([(
            key.clone(),
            (now + time::Duration::seconds(1), Some("QUEUED".into())),
        )]);

        assert_eq!(cached_merge_queue_state(&cache, &key, now), None);
        cache_merge_queue_state(&mut cache, ("acme/web".into(), 2), now, None, 2);
        assert!(!cache.contains_key(&key));
    }
}
