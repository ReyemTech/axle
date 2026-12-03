//! Conditional GETs to the GitHub REST API, with the rate-limit reading and our own error
//! words. The token goes only to `AXL_GITHUB_API_URL`, in the `Authorization` header, for a
//! repo path Axle built from a project key; redirects are not followed, so it never goes
//! anywhere else. No error carries reqwest's error (which can hold a URL) or the token.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, ETAG, HeaderMap, IF_NONE_MATCH, LINK, USER_AGENT};
use serde::de::DeserializeOwned;
use time::OffsetDateTime;

use super::api::{
    ENQUEUE_MUTATION, GqlEnqueueResponse, GqlError, GqlPull, GqlQueueResponse, GqlResponse,
    GqlThreads, GqlThreadsResponse, MERGE_QUEUE_QUERY, MergeQueueEntry, MergeResult,
    REVIEW_STATE_QUERY, REVIEW_THREADS_QUERY,
};
use super::budget::QueueCache;
use super::credentials::{GithubCredentials, TokenPurpose};
use crate::clock::Clock;
use crate::delivery::links::RepoRef;
use crate::store::Store;

/// How long one request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// A rate limit without a usable reset time pauses this long.
const DEFAULT_PAUSE: time::Duration = time::Duration::minutes(1);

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
    #[error("storage error: {0}")]
    Store(String),
}

/// How a PR is merged, in GitHub's words (`merge_method`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }

    /// The methods to try, in order (a merge commit, then squash, then rebase): those the
    /// repository allows, and those GitHub did not say (a field it left out), never one it
    /// says is off. At most the three.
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
    #[error("GitHub refused the merge (405): the pull request cannot be merged as it stands")]
    NotMergeable,
    #[error("GitHub refused the merge (405): the repository does not allow that merge method")]
    MethodNotAllowed,
    /// The base branch takes changes only through its merge queue; the PR is enqueued
    /// instead (`GithubClient::enqueue`).
    #[error("GitHub refused the merge (405): the base branch requires its merge queue")]
    QueueRequired,
    #[error("GitHub did not add the pull request to the merge queue")]
    QueueRefused,
    #[error("GitHub refused the merge (409): the pull request's head moved since Axle read it")]
    HeadMoved,
    #[error("GitHub refused the merge (422): it did not accept the request")]
    Invalid,
    #[error("GitHub refused the merge (403): the merge token may not merge in this repository")]
    Forbidden,
    #[error("GitHub: no access to the repository or pull request")]
    NoAccess,
    #[error("{0}")]
    Gh(GhError),
}

/// `HH:MM` UTC, for error and banner words.
pub fn hhmm(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!("{:02}:{:02}", t.hour(), t.minute())
}

pub struct GithubClient {
    http: reqwest::Client,
    api_url: String,
    creds: Arc<dyn GithubCredentials>,
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    rate: Mutex<RateInfo>,
    /// Which base branches have a merge queue, as last read (`has_merge_queue`).
    queues: Mutex<QueueCache>,
    /// Counts requests and keeps the rate reading (`axl_github_*`), when set.
    metrics: Option<Arc<crate::metrics::Metrics>>,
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
            queues: Mutex::new(QueueCache::default()),
            metrics: None,
        }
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
                REVIEW_STATE_QUERY,
                serde_json::json!({ "owner": repo.owner, "name": repo.name, "number": number }),
            )
            .await?;
        Ok(body
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.pull_request))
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

    /// Whether `branch` of `repo` has a merge queue (`MERGE_QUEUE_QUERY`, one GraphQL `POST`
    /// with the read token). The answer is kept for a poll interval per repo and branch
    /// (`budget::QueueCache`), so a task page that renders often asks GitHub at most once a
    /// cycle; a failed read is not kept.
    pub async fn has_merge_queue(&self, repo: &RepoRef, branch: &str) -> Result<bool, GhError> {
        let key = format!("{repo}:{branch}");
        let now = self.clock.now();
        if let Some(known) = self.queues.lock().expect("queue lock").get(&key, now) {
            return Ok(known);
        }
        let body: GqlQueueResponse = self
            .graphql(
                repo,
                TokenPurpose::Read,
                MERGE_QUEUE_QUERY,
                serde_json::json!({ "owner": repo.owner, "name": repo.name, "branch": branch }),
            )
            .await?;
        let Some(repository) = body.data.and_then(|d| d.repository) else {
            return Err(GhError::NotFound);
        };
        let queued = repository.merge_queue.is_some();
        self.queues
            .lock()
            .expect("queue lock")
            .put(key, queued, now);
        Ok(queued)
    }

    /// Adds PR `node_id` (the REST payload's `node_id`) to its base branch's merge queue
    /// with the merge token (`ENQUEUE_MUTATION`), only while its head is still `sha`
    /// (`expectedHeadOid`). Nothing is retried; GitHub's error text is read only to choose
    /// our words, never shown.
    pub async fn enqueue(
        &self,
        repo: &RepoRef,
        node_id: &str,
        sha: &str,
    ) -> Result<MergeQueueEntry, MergeRefused> {
        if !self.can_merge(repo).await {
            return Err(MergeRefused::NoMergeToken);
        }
        let body: GqlEnqueueResponse = self
            .graphql(
                repo,
                TokenPurpose::Merge,
                ENQUEUE_MUTATION,
                serde_json::json!({ "id": node_id, "head": sha }),
            )
            .await
            .map_err(|e| match e {
                GhError::NotFound => MergeRefused::NoAccess,
                other => MergeRefused::Gh(other),
            })?;
        if !body.errors.is_empty() {
            return Err(enqueue_refusal(&body.errors));
        }
        body.data
            .and_then(|d| d.enqueue_pull_request)
            .and_then(|p| p.merge_queue_entry)
            .ok_or(MergeRefused::QueueRefused)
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
    pub async fn merge(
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
                // GitHub's message is read only to tell "this method is off" from "this PR
                // cannot merge"; it is never shown.
                let bytes = resp.bytes().await.unwrap_or_default();
                let message = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| {
                        v.get("message")
                            .and_then(|m| m.as_str())
                            .map(str::to_lowercase)
                    })
                    .unwrap_or_default();
                if message.contains("merge queue") {
                    MergeRefused::QueueRequired
                } else if message.contains("not allowed") {
                    MergeRefused::MethodNotAllowed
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

/// Our word for GitHub's refusal of `enqueuePullRequest`: by the error's `type` where GitHub
/// gives one, else a moved head when the message speaks of the expected head.
fn enqueue_refusal(errors: &[GqlError]) -> MergeRefused {
    let kinds = |k: &str| errors.iter().any(|e| e.kind.as_deref() == Some(k));
    if kinds("FORBIDDEN") {
        return MergeRefused::Forbidden;
    }
    if kinds("NOT_FOUND") {
        return MergeRefused::NoAccess;
    }
    let head_moved = errors.iter().any(|e| {
        let m = e.message.to_lowercase();
        m.contains("expected head") || m.contains("head oid") || m.contains("expectedheadoid")
    });
    if head_moved {
        MergeRefused::HeadMoved
    } else {
        MergeRefused::QueueRefused
    }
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
}
