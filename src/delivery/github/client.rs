//! Conditional GETs to the GitHub REST API, with the rate-limit reading and our own error
//! words. The token goes only to `AXL_GITHUB_API_URL`, in the `Authorization` header, for a
//! repo path Axle built from a project key; redirects are not followed, so it never goes
//! anywhere else. No error carries reqwest's error (which can hold a URL) or the token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, ETAG, HeaderMap, IF_NONE_MATCH, LINK, USER_AGENT};
use serde::de::DeserializeOwned;
use time::OffsetDateTime;

use super::api::{
    AsyncMergeResponse, CompareResult, ENQUEUE_PULL_REQUEST, GqlEnqueueResponse, GqlError,
    GqlMergeQueueEntry, GqlMergeQueueEntryResponse, GqlMergeQueueResponse, MERGE_QUEUE_ENTRY_QUERY,
    MERGE_QUEUE_QUERY, MergeQueueEntry, MergeResult,
};
use super::credentials::{
    CredentialError, CredentialSource, GithubCredentials, Resolved, ReviewContext, TokenPurpose,
};
use super::stacks::{self, RemoteStack, Unstacked};
use crate::clock::Clock;
use crate::delivery::links::RepoRef;
pub use crate::domain::MergeMethod;
use crate::shared::github_capability::{
    Capability, CredentialKind, RolePermissions, Verdict, from_role,
};
use crate::store::Store;

#[path = "rebuild.rs"]
mod rebuild;

pub(crate) use crate::shared::forge::REQUEST_TIMEOUT;

/// A rate limit without a usable reset time pauses this long.
const DEFAULT_PAUSE: time::Duration = time::Duration::minutes(1);
const REST_API_VERSION: &str = "2022-11-28";
/// Maximum pages read when reconciling labels. Exceeding the cap fails closed so a partial
/// label listing can never cause Axle to leave stale labels behind unnoticed.
const MAX_LABEL_PAGES: u32 = 30;
/// The description that marks a repository label as Axle-owned.
const AXLE_LABEL_MARKER: &str = "Managed by Axle (delivery engine).";
/// Maximum pages read when reconciling issues and Projects v2 items.
const MAX_TASK_SOURCE_PAGES: u32 = 30;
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

/// A current GitHub Issue read for task source reconciliation.
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct GithubIssue {
    pub number: i64,
    pub node_id: String,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub labels: Vec<GithubIssueLabel>,
    pub state: String,
    pub html_url: String,
    #[serde(default)]
    pub pull_request: Option<serde_json::Value>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub created_at: Option<time::OffsetDateTime>,
}

#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct GithubIssueLabel {
    pub name: String,
}

#[derive(Debug, serde::Deserialize)]
struct GithubRepositoryAccess {
    #[serde(default)]
    permissions: RolePermissions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubProjectIssue {
    pub node_id: String,
    pub number: i64,
    pub status: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2Response {
    data: Option<ProjectsV2Data>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2Data {
    node: Option<ProjectsV2Node>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2Node {
    items: ProjectsV2Items,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2Items {
    nodes: Vec<ProjectsV2Item>,
    page_info: ProjectsV2PageInfo,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2Item {
    content: Option<ProjectsV2Content>,
    field_value_by_name: Option<ProjectsV2Status>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2Content {
    id: Option<String>,
    number: Option<i64>,
    repository: Option<ProjectsV2Repository>,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2Repository {
    name_with_owner: String,
}
#[derive(Debug, serde::Deserialize)]
struct ProjectsV2Status {
    name: String,
}
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectsV2PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

const PROJECT_V2_ITEMS_QUERY: &str = "query($project: ID!, $field: String!, $after: String) { node(id: $project) { ... on ProjectV2 { items(first: 100, after: $after) { nodes { content { ... on Issue { id number repository { nameWithOwner } } } fieldValueByName(name: $field) { ... on ProjectV2ItemFieldSingleSelectValue { name } } } pageInfo { hasNextPage endCursor } } } } }";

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
    /// The chosen credential could not be used; the error names it.
    #[error("{0}")]
    Credential(CredentialError),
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
    #[error("GitHub App cannot write pull requests")]
    MissingPullRequestWrite,
    #[error("reply posted, but GitHub could not resolve the review thread")]
    ReplyPostedResolveFailed,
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

/// Why GitHub did not merge. Only enqueue refusals include sanitized GraphQL detail.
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
    #[error("GitHub did not add the pull request to its merge queue: {0}")]
    QueuePending(String),
    #[error("GitHub refused queue admission: {0}")]
    QueueBlocked(String),
    #[error("GitHub refused the merge (403): the merge token may not merge in this repository")]
    Forbidden,
    /// `Forbidden` for a credential other than the env merge token, named.
    #[error("GitHub refused the merge (403): {credential} may not merge in this repository")]
    ForbiddenBy { credential: String },
    #[error("GitHub: no access to the repository or pull request")]
    NoAccess,
    #[error("{0}")]
    Gh(GhError),
}

/// Why a stacks API request failed, in our own words (GitHub's message is not passed on).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StackError {
    /// `404`: stacked pull requests are not enabled for the repository, the stack or PR is
    /// gone, or the credential cannot see the repository.
    #[error("GitHub (404): stacked pull requests are not available here, or no access")]
    Unavailable,
    /// `422` (or `400`): GitHub did not accept the change, e.g. the PRs do not form a
    /// base-to-head chain, one is in another stack, or is merged or closed.
    #[error("GitHub refused the stack change (422): it did not accept the request")]
    Invalid,
    /// `403` that is not a rate limit: the credential may not change stacks here.
    #[error("GitHub refused the stack change (403): {credential} may not change stacks here")]
    Forbidden { credential: String },
    #[error("{0}")]
    Gh(GhError),
}

impl StackError {
    /// The stable class word (`stacks_unavailable`, `stack_invalid`, `forbidden`, or the
    /// forge error's own class).
    pub fn class(&self) -> String {
        match self {
            Self::Unavailable => "stacks_unavailable".into(),
            Self::Invalid => "stack_invalid".into(),
            Self::Forbidden { .. } => "forbidden".into(),
            Self::Gh(e) => crate::delivery::engine::perform::gh_class(e),
        }
    }
}

/// A failed stacks answer in our words: `404` unavailable, `400`/`422` invalid, a `403` or
/// `429` rate limit as one, any other `403` forbidden (naming the credential), the rest as
/// `classify` reads them.
fn stack_refusal(
    status: StatusCode,
    headers: &HeaderMap,
    body: &[u8],
    source: &CredentialSource,
    now: OffsetDateTime,
) -> StackError {
    match status.as_u16() {
        404 => StackError::Unavailable,
        400 | 422 => StackError::Invalid,
        403 | 429 => match rate_limit(status.as_u16(), headers, body, now) {
            Some(limit) => StackError::Gh(limit),
            None if status == StatusCode::FORBIDDEN => StackError::Forbidden {
                credential: source.short(),
            },
            None => StackError::Gh(GhError::Secondary),
        },
        _ => StackError::Gh(classify(status, headers, now)),
    }
}

/// A credential failure in our words: an unreachable provider stays `Credentials`, a named
/// failure (a key mismatch, a refused App mint) keeps its name.
fn cred_err(e: CredentialError) -> GhError {
    match e {
        CredentialError::Unavailable => GhError::Credentials,
        named => GhError::Credential(named),
    }
}

/// `HH:MM` UTC, for error and banner words.
pub fn hhmm(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!("{:02}:{:02}", t.hour(), t.minute())
}

type MergeQueueCache = HashMap<(String, i64), (OffsetDateTime, Option<String>)>;

#[derive(serde::Deserialize)]
struct LiveThreadsResponse {
    data: Option<LiveThreadsData>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct LiveThreadsData {
    repository: Option<LiveThreadsRepository>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveThreadsRepository {
    pull_request: Option<LiveThreadsPr>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveThreadsPr {
    review_threads: LiveThreadConnection,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveThreadConnection {
    nodes: Vec<LiveThread>,
    page_info: LiveThreadPageInfo,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveThreadPageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveThread {
    is_resolved: bool,
    path: Option<String>,
    comments: LiveThreadComments,
}

#[derive(serde::Deserialize)]
struct LiveThreadComments {
    nodes: Vec<LiveThreadComment>,
}

#[derive(serde::Deserialize)]
struct LiveThreadComment {
    id: String,
    body: String,
}

/// Which credential posts a comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Poster {
    /// The write credential (`TokenPurpose::Merge`): the GitHub App where it covers the repo.
    Write,
    /// The owner's own token for the task, never the App (`GithubCredentials::resolve_pat`).
    Pat(ReviewContext),
}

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

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
struct WireIssueLabel {
    name: String,
    description: Option<String>,
}

fn path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn label_color(name: &str) -> &'static str {
    if name.starts_with("risk:") {
        "d93f0b"
    } else if name.starts_with("agent:") {
        "5319e7"
    } else {
        match name {
            "axle" => "1d76db",
            "security" | "breaking" => "b60205",
            "bug" => "d73a4a",
            "feature" => "0e8a16",
            "performance" => "fbca04",
            "stacked" => "c5def5",
            _ => "ededed",
        }
    }
}

impl GithubClient {
    /// Return the repository and pull request number that own a review-thread node.
    pub async fn review_thread_pr(&self, repo: &RepoRef, thread_id: &str) -> Result<i64, GhError> {
        const QUERY: &str = "query($id: ID!) { node(id: $id) { ... on PullRequestReviewThread { pullRequest { number repository { nameWithOwner } } } } }";
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            data: Option<Data>,
            #[serde(default)]
            errors: Vec<GqlError>,
        }
        #[derive(serde::Deserialize)]
        struct Data {
            node: Option<Node>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Node {
            pull_request: Option<PullRequestNode>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PullRequestNode {
            number: i64,
            repository: RepositoryNode,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RepositoryNode {
            name_with_owner: String,
        }
        let response: Response = self
            .graphql(
                repo,
                TokenPurpose::Read,
                QUERY,
                serde_json::json!({"id":thread_id}),
            )
            .await?;
        if !response.errors.is_empty() {
            return Err(GhError::Graphql);
        }
        let pr = response
            .data
            .and_then(|d| d.node)
            .and_then(|n| n.pull_request)
            .ok_or(GhError::NotFound)?;
        if !pr
            .repository
            .name_with_owner
            .eq_ignore_ascii_case(&format!("{}/{}", repo.owner, repo.name))
        {
            return Err(GhError::NotFound);
        }
        Ok(pr.number)
    }

    /// Reply to a review thread, optionally resolving it after GitHub accepts the reply.
    /// The two mutations are sequential; a resolve error is returned after the reply exists.
    pub async fn reply_review_thread(
        &self,
        repo: &RepoRef,
        thread_id: &str,
        body: &str,
        resolve: bool,
        poster: Poster,
    ) -> Result<bool, GhError> {
        const REPLY: &str = "mutation($thread: ID!, $body: String!) { addPullRequestReviewThreadReply(input: { pullRequestReviewThreadId: $thread, body: $body }) { comment { id } } }";
        const RESOLVE: &str = "mutation($thread: ID!) { resolveReviewThread(input: { threadId: $thread }) { thread { isResolved } } }";
        #[derive(serde::Deserialize)]
        struct Response {
            #[serde(default)]
            errors: Vec<GqlError>,
            data: Option<serde_json::Value>,
        }
        let reply: Response = self
            .graphql_as(
                repo,
                REPLY,
                serde_json::json!({"thread":thread_id,"body":body}),
                poster,
            )
            .await?;
        if let Some(error) = reply.errors.first() {
            return Err(graphql_mutation_error(error));
        }
        if reply
            .data
            .and_then(|d| {
                d.pointer("/addPullRequestReviewThreadReply/comment/id")
                    .cloned()
            })
            .is_none()
        {
            return Err(GhError::Graphql);
        }
        if !resolve {
            return Ok(false);
        }
        let resolved: Response = self
            .graphql_as(
                repo,
                RESOLVE,
                serde_json::json!({"thread":thread_id}),
                poster,
            )
            .await
            .map_err(|_| GhError::ReplyPostedResolveFailed)?;
        if !resolved.errors.is_empty()
            || !resolved
                .data
                .and_then(|d| {
                    d.pointer("/resolveReviewThread/thread/isResolved")
                        .and_then(serde_json::Value::as_bool)
                })
                .unwrap_or(false)
        {
            return Err(GhError::ReplyPostedResolveFailed);
        }
        Ok(true)
    }

    /// The unresolved review threads currently present on `number`, as their first-comment
    /// IDs and finding titles. A partial read is an error: callers that use this as a mutation
    /// guard must never act on an incomplete thread list.
    pub async fn unresolved_review_threads(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Vec<(String, String)>, GhError> {
        const MAX_PAGES: usize = 10;
        let mut after: Option<String> = None;
        let mut threads = Vec::new();
        for page in 0..MAX_PAGES {
            let response: LiveThreadsResponse = self
                .graphql(
                    repo,
                    TokenPurpose::Merge,
                    crate::delivery::engine::github::THREADS_QUERY,
                    serde_json::json!({
                        "owner": repo.owner,
                        "name": repo.name,
                        "n": number,
                        "after": after,
                    }),
                )
                .await?;
            if !response.errors.is_empty() {
                return Err(GhError::Graphql);
            }
            let pr = response
                .data
                .and_then(|data| data.repository)
                .and_then(|repository| repository.pull_request)
                .ok_or(GhError::Graphql)?;
            for thread in pr.review_threads.nodes {
                if thread.is_resolved {
                    continue;
                }
                if let Some(body) = thread.comments.nodes.first().map(|c| c.body.as_str()) {
                    let title = crate::delivery::github::findings::finding_title(body);
                    threads.push((
                        thread.comments.nodes[0].id.clone(),
                        if title.is_empty() {
                            thread.path.unwrap_or_else(|| "a review thread".into())
                        } else {
                            title
                        },
                    ));
                }
            }
            if !pr.review_threads.page_info.has_next_page {
                return Ok(threads);
            }
            after = pr.review_threads.page_info.end_cursor;
            if after.is_none() || page + 1 == MAX_PAGES {
                return Err(GhError::Graphql);
            }
        }
        Err(GhError::Graphql)
    }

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

    /// Sends `req`, timed into `axl_github_request_seconds{endpoint}` when metrics are set.
    /// `endpoint` comes from a closed set named at each call site, never from the URL.
    async fn timed_send(
        &self,
        endpoint: &'static str,
        req: reqwest::RequestBuilder,
    ) -> reqwest::Result<reqwest::Response> {
        let started = std::time::Instant::now();
        let resp = req.send().await;
        if let Some(m) = &self.metrics {
            m.github_request_seconds(endpoint, started.elapsed());
        }
        resp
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

    /// Reads one current Issue by number. Pull requests are returned by GitHub's issues API
    /// too and are identified by `pull_request`; callers must exclude them from intake.
    pub async fn read_issue(&self, repo: &RepoRef, number: i64) -> Result<GithubIssue, GhError> {
        if number <= 0 {
            return Err(GhError::NotFound);
        }
        match self
            .get_fresh::<GithubIssue>(repo, &format!("/issues/{number}"))
            .await?
        {
            Fetched::Fresh { body, .. } if body.number == number => Ok(body),
            Fetched::Fresh { .. } | Fetched::NotModified => Err(GhError::Decode),
        }
    }

    /// Current issue conversation, used to reconcile an ambiguous comment timeout by marker.
    pub async fn issue_comments(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Vec<serde_json::Value>, GhError> {
        let mut comments = Vec::new();
        let mut page = 1;
        loop {
            if page > MAX_TASK_SOURCE_PAGES {
                return Err(GhError::Decode);
            }
            match self
                .get_fresh::<Vec<serde_json::Value>>(
                    repo,
                    &format!("/issues/{number}/comments?per_page=100&page={page}"),
                )
                .await?
            {
                Fetched::Fresh {
                    body, next_page, ..
                } => {
                    comments.extend(body);
                    match next_page {
                        Some(next) if next == page + 1 => page = next,
                        Some(_) => return Err(GhError::Decode),
                        None => return Ok(comments),
                    }
                }
                Fetched::NotModified => return Err(GhError::Decode),
            }
        }
    }

    /// Closes a GitHub Issue. The task source worker calls this only for its final effect.
    pub async fn close_issue(&self, repo: &RepoRef, number: i64) -> Result<(), GhError> {
        if number <= 0 || !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        let Resolved { token, source } = self
            .creds
            .resolve(repo, TokenPurpose::Merge)
            .await
            .map_err(cred_err)?
            .ok_or(GhError::NoToken)?;
        let path = format!("/repos/{}/{}/issues/{number}", repo.owner, repo.name);
        let req = self
            .http
            .patch(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({"state":"closed"}));
        let response = self
            .timed_send("close_issue", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        drop(token);
        self.read_rate(response.headers());
        self.reject(&source, response.status()).await;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(classify(
                response.status(),
                response.headers(),
                self.clock.now(),
            ))
        }
    }

    /// Adds a non-closing source issue reference to a linked PR body, preserving existing text.
    /// GitHub's closing keywords would violate final-stage-only lifecycle semantics. The stable
    /// marker lets a retried effect reconcile a timeout without appending twice.
    pub async fn ensure_pr_related_issue(
        &self,
        pr_repo: &RepoRef,
        source_repo: &RepoRef,
        pr: i64,
        issue: i64,
        marker: &str,
    ) -> Result<(), GhError> {
        let current = match self
            .get_fresh::<serde_json::Value>(pr_repo, &format!("/issues/{pr}"))
            .await?
        {
            Fetched::Fresh { body, .. } => body
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            Fetched::NotModified => return Err(GhError::Decode),
        };
        if current.contains(marker) {
            return Ok(());
        }
        let issue_ref = if pr_repo == source_repo {
            format!("#{issue}")
        } else {
            format!("{source_repo}#{issue}")
        };
        let body = format!(
            "{}{}Related to {}\n{}",
            current,
            if current.is_empty() { "" } else { "\n\n" },
            issue_ref,
            marker
        );
        let Resolved { token, source } = self
            .creds
            .resolve(pr_repo, TokenPurpose::Merge)
            .await
            .map_err(cred_err)?
            .ok_or(GhError::NoToken)?;
        let path = format!("/repos/{}/{}/issues/{pr}", pr_repo.owner, pr_repo.name);
        let req = self
            .http
            .patch(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({"body":body}));
        let response = self
            .timed_send("link_issue", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        drop(token);
        self.read_rate(response.headers());
        self.reject(&source, response.status()).await;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(classify(
                response.status(),
                response.headers(),
                self.clock.now(),
            ))
        }
    }

    /// Lists current Issues for a bounded reconciliation run. Reconciliation fails closed
    /// when pagination is malformed, skips a page, or exceeds the cap.
    pub async fn list_issues(&self, repo: &RepoRef) -> Result<Vec<GithubIssue>, GhError> {
        self.list_issues_where(repo, "state=all", false).await
    }

    /// Open Issues updated at or after `since` (GitHub's `since` filter), most recently
    /// updated first. Unlike `list_issues` it does not fail at the page cap: it returns the
    /// pages it read and logs a warning, so a busy repository still gets its newest Issues
    /// (imports are idempotent, and the next pass reads them again).
    pub async fn list_open_issues_since(
        &self,
        repo: &RepoRef,
        since: OffsetDateTime,
    ) -> Result<Vec<GithubIssue>, GhError> {
        let since = since
            .replace_nanosecond(0)
            .unwrap_or(since)
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| GhError::Decode)?;
        let query = format!("state=open&since={since}&sort=updated&direction=desc");
        self.list_issues_where(repo, &query, true).await
    }

    /// Pages through `/issues?{query}`. Malformed or skipped pagination always fails;
    /// running past `MAX_TASK_SOURCE_PAGES` fails unless `partial_at_cap`.
    async fn list_issues_where(
        &self,
        repo: &RepoRef,
        query: &str,
        partial_at_cap: bool,
    ) -> Result<Vec<GithubIssue>, GhError> {
        let mut page = 1;
        let mut issues = Vec::new();
        for index in 0..MAX_TASK_SOURCE_PAGES {
            let path = format!("/issues?{query}&per_page=100&page={page}");
            let Fetched::Fresh {
                body, next_page, ..
            } = self.get_fresh::<Vec<GithubIssue>>(repo, &path).await?
            else {
                return Err(GhError::Decode);
            };
            if body
                .iter()
                .any(|issue| issue.number <= 0 || issue.node_id.is_empty())
            {
                return Err(GhError::Decode);
            }
            issues.extend(
                body.into_iter()
                    .filter(|issue| issue.pull_request.is_none()),
            );
            match next_page {
                None => return Ok(issues),
                Some(next) if next == page + 1 && index + 1 < MAX_TASK_SOURCE_PAGES => page = next,
                Some(next) if next == page + 1 && partial_at_cap => {
                    eprintln!(
                        "axl: github: issue scan of {repo} reached the {MAX_TASK_SOURCE_PAGES}-page cap; using the pages read"
                    );
                    return Ok(issues);
                }
                Some(_) => return Err(GhError::Decode),
            }
        }
        Err(GhError::Decode)
    }

    /// Lightweight configuration probe that checks Issues access without scanning a repository.
    pub async fn probe_issue_access(&self, repo: &RepoRef) -> Result<(), GhError> {
        match self
            .get_fresh::<Vec<GithubIssue>>(repo, "/issues?state=open&per_page=1&page=1")
            .await?
        {
            Fetched::Fresh { .. } => Ok(()),
            Fetched::NotModified => Err(GhError::Decode),
        }
    }

    /// What the `purpose` credential may do on `repo` (`GithubCredentials::capabilities`),
    /// and, only when that is `Unknown` for a token, one `GET /repos/{repo}`: a role below
    /// the capability's proves it missing (a sufficient role proves nothing). For checks a
    /// person starts (the task-source save), never for the engine.
    pub async fn capability_probed(
        &self,
        repo: &RepoRef,
        purpose: TokenPurpose,
        cap: Capability,
    ) -> Verdict {
        let what = cap.words();
        let judged = match self.creds.capabilities(repo, purpose, Some(&[cap])).await {
            Ok(Some(judged)) => judged,
            Ok(None) => {
                return Verdict::Missing {
                    what,
                    cause: format!("No {} credential covers {repo}.", purpose.as_str()),
                    fix: String::new(),
                };
            }
            Err(e) => {
                return Verdict::Missing {
                    what,
                    cause: format!("{repo}: {e}."),
                    fix: String::new(),
                };
            }
        };
        let verdict = judged.verdict(cap);
        if !matches!(verdict, Verdict::Unknown { .. }) || judged.kind == CredentialKind::App {
            return verdict;
        }
        let fetched = match purpose {
            TokenPurpose::Read => self.get_fresh::<GithubRepositoryAccess>(repo, "").await,
            TokenPurpose::Merge => {
                self.get_fresh_for_merge::<GithubRepositoryAccess>(repo, "")
                    .await
            }
        };
        match fetched {
            Ok(Fetched::Fresh { body, .. }) => from_role(
                &body.permissions,
                judged.kind,
                &judged.source.short(),
                cap,
                &repo.to_string(),
            ),
            Ok(Fetched::NotModified) => verdict,
            Err(e) => Verdict::Missing {
                what,
                cause: format!("{repo}: {e}."),
                fix: String::new(),
            },
        }
    }

    /// Lists Issues whose current Projects v2 single-select field matches `todo_value`.
    /// A missing node, GraphQL error, absent end cursor, or page-cap overflow is an error;
    /// partial results are never presented as a complete reconciliation.
    pub async fn list_project_issues(
        &self,
        repo: &RepoRef,
        project_node_id: &str,
        status_field: &str,
        todo_value: &str,
    ) -> Result<Vec<GithubProjectIssue>, GhError> {
        if project_node_id.is_empty() || status_field.is_empty() || todo_value.is_empty() {
            return Err(GhError::NotFound);
        }
        let expected_repo = format!("{}/{}", repo.owner, repo.name);
        let mut after: Option<String> = None;
        let mut issues = Vec::new();
        for index in 0..MAX_TASK_SOURCE_PAGES {
            let response: ProjectsV2Response = self.graphql(
                repo,
                TokenPurpose::Read,
                PROJECT_V2_ITEMS_QUERY,
                serde_json::json!({"project": project_node_id, "field": status_field, "after": after}),
            ).await?;
            if !response.errors.is_empty() {
                return Err(GhError::Graphql);
            }
            let items = response
                .data
                .and_then(|d| d.node)
                .ok_or(GhError::Graphql)?
                .items;
            for item in items.nodes {
                let Some(content) = item.content else {
                    continue;
                };
                let (Some(node_id), Some(number), Some(repository)) =
                    (content.id, content.number, content.repository)
                else {
                    continue;
                };
                if repository
                    .name_with_owner
                    .eq_ignore_ascii_case(&expected_repo)
                    && item
                        .field_value_by_name
                        .as_ref()
                        .is_some_and(|v| v.name == todo_value)
                {
                    issues.push(GithubProjectIssue {
                        node_id,
                        number,
                        status: item.field_value_by_name.map(|v| v.name),
                    });
                }
            }
            if !items.page_info.has_next_page {
                return Ok(issues);
            }
            let next = items
                .page_info
                .end_cursor
                .filter(|c| !c.is_empty())
                .ok_or(GhError::Graphql)?;
            if index + 1 == MAX_TASK_SOURCE_PAGES || after.as_ref() == Some(&next) {
                return Err(GhError::Graphql);
            }
            after = Some(next);
        }
        Err(GhError::Graphql)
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
        let Resolved { token, source } = self
            .creds
            .resolve(repo, TokenPurpose::Merge)
            .await
            .map_err(cred_err)?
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
        let resp = self
            .timed_send("retarget", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        self.read_rate(resp.headers());
        self.reject(&source, resp.status()).await;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(classify(resp.status(), resp.headers(), self.clock.now()))
    }

    /// A PR's full body (`GET /pulls/N`, fresh, with the write credential): the snapshot
    /// keeps only its first `BODY_MAX` characters. `None` for an empty body.
    pub async fn pr_body(&self, repo: &RepoRef, number: i64) -> Result<Option<String>, GhError> {
        #[derive(serde::Deserialize)]
        struct WireBody {
            body: Option<String>,
        }
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) || number <= 0 {
            return Err(GhError::NotFound);
        }
        match self
            .get_fresh_for_merge::<WireBody>(repo, &format!("/pulls/{number}"))
            .await?
        {
            Fetched::Fresh { body, .. } => Ok(body.body),
            Fetched::NotModified => Err(GhError::Decode),
        }
    }

    /// Replace a PR's body with the write-capable credential. `body` is JSON data.
    pub async fn set_pr_body(
        &self,
        repo: &RepoRef,
        number: i64,
        body: &str,
    ) -> Result<(), GhError> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) || number <= 0 {
            return Err(GhError::NotFound);
        }
        let Resolved { token, source } = self
            .creds
            .resolve(repo, TokenPurpose::Merge)
            .await
            .map_err(cred_err)?
            .ok_or(GhError::NoToken)?;
        let path = format!("/repos/{}/{}/pulls/{number}", repo.owner, repo.name);
        let req = self
            .http
            .patch(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({ "body": body }));
        drop(token);
        let resp = self
            .timed_send("pr_body", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        self.read_rate(resp.headers());
        self.reject(&source, resp.status()).await;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(classify(resp.status(), resp.headers(), self.clock.now()))
    }

    /// The stack holding PR `number` (`GET /stacks?pull_request=N`) with the read
    /// credential; `None` when it is in none.
    pub async fn stack_for_pr(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Option<RemoteStack>, StackError> {
        if number <= 0 {
            return Err(StackError::Gh(GhError::NotFound));
        }
        let path = stacks::for_pr_path(&repo.owner, &repo.name, number);
        let (_, bytes) = self
            .stack_send(repo, reqwest::Method::GET, &path, None, TokenPurpose::Read)
            .await?;
        let found: Vec<RemoteStack> =
            serde_json::from_slice(&bytes).map_err(|_| StackError::Gh(GhError::Decode))?;
        Ok(found.into_iter().find(|s| s.members().contains(&number)))
    }

    /// Register `prs` (bottom to top, each based on the one below) as a new stack
    /// (`POST /stacks`) with the write credential. Returns the stack GitHub made.
    pub async fn create_stack(
        &self,
        repo: &RepoRef,
        prs: &[i64],
    ) -> Result<RemoteStack, StackError> {
        if prs.is_empty() || prs.iter().any(|n| *n <= 0) {
            return Err(StackError::Invalid);
        }
        let path = stacks::create_path(&repo.owner, &repo.name);
        let body = serde_json::to_value(stacks::StackPulls { pull_requests: prs })
            .map_err(|_| StackError::Invalid)?;
        let (_, bytes) = self
            .stack_send(
                repo,
                reqwest::Method::POST,
                &path,
                Some(body),
                TokenPurpose::Merge,
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|_| StackError::Gh(GhError::Decode))
    }

    /// Append `prs` (only the new ones, from just above the current top upward) to stack
    /// `stack` (`POST /stacks/{stack}/add`) with the write credential. Returns the stack.
    pub async fn add_to_stack(
        &self,
        repo: &RepoRef,
        stack: i64,
        prs: &[i64],
    ) -> Result<RemoteStack, StackError> {
        if stack <= 0 || prs.is_empty() || prs.iter().any(|n| *n <= 0) {
            return Err(StackError::Invalid);
        }
        let path = stacks::add_path(&repo.owner, &repo.name, stack);
        let body = serde_json::to_value(stacks::StackPulls { pull_requests: prs })
            .map_err(|_| StackError::Invalid)?;
        let (_, bytes) = self
            .stack_send(
                repo,
                reqwest::Method::POST,
                &path,
                Some(body),
                TokenPurpose::Merge,
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|_| StackError::Gh(GhError::Decode))
    }

    /// Remove stack `stack` (`POST /stacks/{stack}/unstack`) with the write credential.
    /// GitHub keeps merged or queued PRs stacked (`Unstacked::Remaining`).
    pub async fn unstack(&self, repo: &RepoRef, stack: i64) -> Result<Unstacked, StackError> {
        if stack <= 0 {
            return Err(StackError::Invalid);
        }
        let path = stacks::unstack_path(&repo.owner, &repo.name, stack);
        let (status, bytes) = self
            .stack_send(
                repo,
                reqwest::Method::POST,
                &path,
                None,
                TokenPurpose::Merge,
            )
            .await?;
        if status == StatusCode::NO_CONTENT || bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Unstacked::Dissolved);
        }
        serde_json::from_slice(&bytes)
            .map(Unstacked::Remaining)
            .map_err(|_| StackError::Gh(GhError::Decode))
    }

    /// Adds `labels` to a pull request (creating each as an Axle-owned repository label when
    /// missing) without touching its other labels.
    pub async fn add_pr_labels(
        &self,
        repo: &RepoRef,
        number: i64,
        labels: &[String],
    ) -> Result<(), GhError> {
        if number <= 0 || !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        self.ensure_axle_labels(repo, labels).await?;
        self.label_request(
            repo,
            reqwest::Method::POST,
            &format!("/issues/{number}/labels"),
            Some(serde_json::json!({ "labels": labels })),
        )
        .await?;
        Ok(())
    }

    /// Adds `labels` to a pull request as plain labels (GitHub creates a missing one without
    /// Axle's marker), so the `pr_labels` reconciliation never takes them off again. A label
    /// the repository already has as an Axle-managed one is that reconciliation's to set:
    /// nothing is added, and the answer is `false`.
    pub async fn add_plain_pr_labels(
        &self,
        repo: &RepoRef,
        number: i64,
        labels: &[String],
    ) -> Result<bool, GhError> {
        if number <= 0 || !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        for name in labels {
            let path = format!("/labels/{}", path_segment(name));
            match self
                .get_fresh_for_merge::<WireIssueLabel>(repo, &path)
                .await
            {
                Ok(Fetched::Fresh { body, .. })
                    if body.description.as_deref() == Some(AXLE_LABEL_MARKER) =>
                {
                    return Ok(false);
                }
                Ok(Fetched::Fresh { .. }) => {}
                Ok(Fetched::NotModified) => return Err(GhError::Decode),
                Err(GhError::Unexpected(404) | GhError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        self.label_request(
            repo,
            reqwest::Method::POST,
            &format!("/issues/{number}/labels"),
            Some(serde_json::json!({ "labels": labels })),
        )
        .await?;
        Ok(true)
    }

    /// Creates each of `desired` that the repository lacks, as an Axle-owned label.
    /// Whether any was created.
    async fn ensure_axle_labels(
        &self,
        repo: &RepoRef,
        desired: &[String],
    ) -> Result<bool, GhError> {
        let mut created = false;
        for name in desired {
            let path = format!("/labels/{}", path_segment(name));
            match self
                .get_fresh_for_merge::<WireIssueLabel>(repo, &path)
                .await
            {
                Ok(Fetched::Fresh { .. }) => {}
                Ok(Fetched::NotModified) => return Err(GhError::Decode),
                Err(GhError::Unexpected(404) | GhError::NotFound) => {
                    let body = serde_json::json!({
                        "name": name,
                        "color": label_color(name),
                        "description": AXLE_LABEL_MARKER,
                    });
                    match self
                        .label_request(repo, reqwest::Method::POST, "/labels", Some(body))
                        .await
                    {
                        Ok(_) => created = true,
                        // A concurrent creator or an existing manual label is a collision.
                        // Keep it untouched and let the issue label operation use its name.
                        Err(GhError::Unexpected(422)) => {}
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }

        Ok(created)
    }

    /// Reconciles Axle's desired labels on a pull request while preserving every label that
    /// Axle did not create. Axle-owned repository labels carry a fixed description marker;
    /// labels with the same name but without that marker are treated as manual.
    pub async fn reconcile_pr_labels(
        &self,
        repo: &RepoRef,
        number: i64,
        desired: &[String],
    ) -> Result<bool, GhError> {
        if number <= 0 || !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        let mut current = Vec::new();
        let mut page = 1;
        let mut pages_read = 0;
        loop {
            let path = format!("/issues/{number}/labels?per_page=100&page={page}");
            let Fetched::Fresh {
                body, next_page, ..
            } = self
                .get_fresh_for_merge::<Vec<WireIssueLabel>>(repo, &path)
                .await?
            else {
                return Err(GhError::Decode);
            };
            current.extend(body);
            pages_read += 1;
            match next_page {
                None => break,
                Some(next) if next > page && pages_read < MAX_LABEL_PAGES => page = next,
                Some(_) => return Err(GhError::Decode),
            }
        }

        let created = self.ensure_axle_labels(repo, desired).await?;

        let current_names: std::collections::HashSet<&str> =
            current.iter().map(|label| label.name.as_str()).collect();
        let add: Vec<&String> = desired
            .iter()
            .filter(|name| !current_names.contains(name.as_str()))
            .collect();
        if !add.is_empty() {
            self.label_request(
                repo,
                reqwest::Method::POST,
                &format!("/issues/{number}/labels"),
                Some(serde_json::json!({ "labels": add })),
            )
            .await?;
        }

        let desired_names: std::collections::HashSet<&str> =
            desired.iter().map(String::as_str).collect();
        let mut changed = created || !add.is_empty();
        for label in current
            .iter()
            .filter(|label| label.description.as_deref() == Some(AXLE_LABEL_MARKER))
            .filter(|label| !desired_names.contains(label.name.as_str()))
        {
            self.label_request(
                repo,
                reqwest::Method::DELETE,
                &format!("/issues/{number}/labels/{}", path_segment(&label.name)),
                None,
            )
            .await?;
            changed = true;
        }
        Ok(changed)
    }

    async fn label_request(
        &self,
        repo: &RepoRef,
        method: reqwest::Method,
        suffix: &str,
        body: Option<serde_json::Value>,
    ) -> Result<Vec<u8>, GhError> {
        let Resolved { token, source: _ } = self
            .creds
            .resolve(repo, TokenPurpose::Merge)
            .await
            .map_err(cred_err)?
            .ok_or(GhError::NoToken)?;
        let path = format!(
            "/repos/{}/{}/{}",
            repo.owner,
            repo.name,
            suffix.trim_start_matches('/')
        );
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", REST_API_VERSION)
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()));
        if let Some(body) = body {
            req = req.json(&body);
        }
        drop(token);
        let response = self
            .timed_send("labels", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        self.read_rate(response.headers());
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.bytes().await.map_err(|_| GhError::Unreachable)?;
        if status.is_success() || status == StatusCode::NO_CONTENT {
            return Ok(bytes.to_vec());
        }
        if status == StatusCode::FORBIDDEN {
            if let Some(error) = rate_limit(status.as_u16(), &headers, &bytes, self.clock.now()) {
                Err(error)
            } else {
                Err(GhError::Unexpected(403))
            }
        } else {
            Err(classify(status, &headers, self.clock.now()))
        }
    }

    /// One stacks API request with the credential `purpose` resolves: the status and body of
    /// a 2xx answer, else the error in our words (`stack_refusal`). `body` is JSON data; the
    /// path is built from a checked repo and numbers only.
    async fn stack_send(
        &self,
        repo: &RepoRef,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
        purpose: TokenPurpose,
    ) -> Result<(StatusCode, Vec<u8>), StackError> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(StackError::Gh(GhError::NotFound));
        }
        let Resolved { token, source } = self
            .creds
            .resolve(repo, purpose)
            .await
            .map_err(|e| StackError::Gh(cred_err(e)))?
            .ok_or(StackError::Gh(GhError::NoToken))?;
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()));
        if let Some(body) = body {
            req = req.json(&body);
        }
        drop(token);
        let resp = self
            .timed_send("stack", req)
            .await
            .map_err(|_| StackError::Gh(GhError::Unreachable))?;
        self.count(crate::metrics::GithubResult::Sent);
        self.read_rate(resp.headers());
        let status = resp.status();
        self.reject(&source, status).await;
        let headers = resp.headers().clone();
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| StackError::Gh(GhError::Unreachable))?;
        if status.is_success() {
            return Ok((status, bytes.to_vec()));
        }
        Err(stack_refusal(
            status,
            &headers,
            &bytes,
            &source,
            self.clock.now(),
        ))
    }

    /// Comment on a PR's conversation (`POST /repos/{o}/{r}/issues/{n}/comments`) with the
    /// write-capable credential: Axle's review requests and its review-cap note. `body` is
    /// JSON data, never part of the URL.
    pub async fn post_comment(
        &self,
        repo: &RepoRef,
        number: i64,
        body: &str,
    ) -> Result<(), GhError> {
        self.post_comment_as(repo, number, body, Poster::Write)
            .await
    }

    /// The owner's own token that would post as `Poster::Pat` on `repo`, without sending
    /// anything: `None` when there is none.
    pub async fn pat_source(
        &self,
        repo: &RepoRef,
        ctx: &ReviewContext,
    ) -> Result<Option<CredentialSource>, CredentialError> {
        Ok(self.creds.resolve_pat(repo, ctx).await?.map(|r| r.source))
    }

    /// The GitHub login of the owner's token for `ctx`, when known.
    pub async fn pat_login(&self, ctx: &ReviewContext) -> Option<String> {
        self.creds.pat_login(ctx).await
    }

    /// `post_comment` with the credential `poster` names.
    pub async fn post_comment_as(
        &self,
        repo: &RepoRef,
        number: i64,
        body: &str,
        poster: Poster,
    ) -> Result<(), GhError> {
        if number <= 0 {
            return Err(GhError::NotFound);
        }
        self.post_as(
            repo,
            &format!("/issues/{number}/comments"),
            &serde_json::json!({ "body": body }),
            poster,
            "comment",
        )
        .await
    }

    /// Sets commit status `context` on `sha` (`POST /repos/{o}/{r}/statuses/{sha}`) with the
    /// write credential: the local reviewer's `axle/review`. `state` is `success`,
    /// `failure`, `pending` or `error`; GitHub keeps the latest per context.
    pub async fn set_commit_status(
        &self,
        repo: &RepoRef,
        sha: &str,
        state: &str,
        context: &str,
        description: &str,
    ) -> Result<(), GhError> {
        if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(GhError::NotFound);
        }
        // GitHub refuses a description over 140 characters.
        let description: String = description.chars().take(140).collect();
        self.post_as(
            repo,
            &format!("/statuses/{sha}"),
            &serde_json::json!({ "state": state, "context": context, "description": description }),
            Poster::Write,
            "status",
        )
        .await
    }

    /// Posts a `COMMENT` review on PR `number` at `commit_id`
    /// (`POST /repos/{o}/{r}/pulls/{n}/reviews`) with the write credential. `comments` are
    /// inline comments, each `{"path", "line", "body"}` on the head side of the diff.
    pub async fn create_review(
        &self,
        repo: &RepoRef,
        number: i64,
        commit_id: &str,
        body: &str,
        comments: &[serde_json::Value],
    ) -> Result<(), GhError> {
        if number <= 0 {
            return Err(GhError::NotFound);
        }
        self.post_as(
            repo,
            &format!("/pulls/{number}/reviews"),
            &serde_json::json!({
                "commit_id": commit_id,
                "event": "COMMENT",
                "body": body,
                "comments": comments,
            }),
            Poster::Write,
            "review",
        )
        .await
    }

    /// `POST /repos/{o}/{r}{tail}` with JSON `payload` and the credential `poster` names.
    async fn post_as(
        &self,
        repo: &RepoRef,
        tail: &str,
        payload: &serde_json::Value,
        poster: Poster,
        endpoint: &'static str,
    ) -> Result<(), GhError> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        let resolved = match poster {
            Poster::Write => self.creds.resolve(repo, TokenPurpose::Merge).await,
            Poster::Pat(ctx) => self.creds.resolve_pat(repo, &ctx).await,
        };
        let Resolved { token, source } = resolved.map_err(cred_err)?.ok_or(GhError::NoToken)?;
        let path = format!("/repos/{}/{}{tail}", repo.owner, repo.name);
        let req = self
            .http
            .post(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(payload);
        drop(token);
        let resp = self
            .timed_send(endpoint, req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        self.read_rate(resp.headers());
        self.reject(&source, resp.status()).await;
        if resp.status().is_success() {
            self.count(crate::metrics::GithubResult::Sent);
            return Ok(());
        }
        let status = resp.status();
        if matches!(poster, Poster::Pat(_)) && status == StatusCode::FORBIDDEN {
            // A 403 with no rate-limit signal refuses the owner's token on this repo
            // (`NotFound`, so the caller falls back to the App); a rate limit stays one.
            let headers = resp.headers().clone();
            let body = resp.bytes().await.unwrap_or_default();
            return Err(
                rate_limit(403, &headers, &body, self.clock.now()).unwrap_or(GhError::NotFound)
            );
        }
        Err(classify(status, resp.headers(), self.clock.now()))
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
        let Resolved { token, source } = self
            .creds
            .resolve(repo, purpose)
            .await
            .map_err(cred_err)?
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
        let resp = self
            .timed_send("rest_get", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        self.reject(&source, status).await;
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

    /// The current state of PR `number`'s merge-queue entry, when it has one (a read up to
    /// 30 seconds old may be reused).
    pub async fn pr_merge_queue_state(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Option<String>, GhError> {
        self.merge_queue_state(repo, number, false).await
    }

    /// [`Self::pr_merge_queue_state`] read from GitHub now, never from the cache (which it
    /// refreshes): for an intervention that must see an enqueue made seconds ago.
    pub async fn pr_merge_queue_state_live(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Option<String>, GhError> {
        self.merge_queue_state(repo, number, true).await
    }

    /// PR `number`'s merge-queue entry read from GitHub now (`None`: not queued). Does not
    /// touch the state cache.
    pub async fn pr_merge_queue_entry_live(
        &self,
        repo: &RepoRef,
        number: i64,
    ) -> Result<Option<GqlMergeQueueEntry>, GhError> {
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
        Ok(data
            .repository
            .and_then(|r| r.pull_request)
            .and_then(|p| p.merge_queue_entry))
    }

    async fn merge_queue_state(
        &self,
        repo: &RepoRef,
        number: i64,
        live: bool,
    ) -> Result<Option<String>, GhError> {
        let key = (format!("{}/{}", repo.owner, repo.name), number);
        let now = self.clock.now();
        let cached = if live {
            None
        } else {
            self.merge_queue_cache
                .lock()
                .ok()
                .and_then(|cache| cached_merge_queue_state(&cache, &key, now))
        };
        if let Some(state) = cached {
            return Ok(state);
        }
        let state = self
            .pr_merge_queue_entry_live(repo, number)
            .await?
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
        let r = self.enqueue_once(repo, node_id, expected_head_oid).await;
        self.name_refusal(repo, r).await
    }

    async fn enqueue_once(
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
            let refusal = enqueue_refusal(&body.errors);
            log_enqueue_refusal(repo, node_id, &refusal.to_string());
            return Err(refusal);
        }
        let entry = body
            .data
            .and_then(|data| data.enqueue_pull_request)
            .and_then(|payload| payload.merge_queue_entry);
        if entry.is_none() {
            log_enqueue_refusal(repo, node_id, "no queue entry in the answer");
        }
        entry.ok_or(MergeRefused::QueueRefused)
    }

    /// Takes PR `node_id` out of its merge queue with the merge credential (auto-merge's
    /// Pause). A PR that is not queued (any more) is refused by GitHub, which reads as
    /// `QueueRefused`.
    pub async fn dequeue(&self, repo: &RepoRef, node_id: &str) -> Result<(), MergeRefused> {
        if node_id.is_empty() {
            return Err(MergeRefused::QueueRefused);
        }
        if !self.can_merge(repo).await {
            return Err(MergeRefused::NoMergeToken);
        }
        let body: serde_json::Value = self
            .graphql(
                repo,
                TokenPurpose::Merge,
                super::api::DEQUEUE_PULL_REQUEST,
                serde_json::json!({ "id": node_id }),
            )
            .await
            .map_err(|error| match error {
                GhError::NotFound => MergeRefused::NoAccess,
                other => MergeRefused::Gh(other),
            })?;
        let refused = body
            .get("errors")
            .and_then(|e| e.as_array())
            .is_some_and(|e| !e.is_empty());
        if refused {
            return Err(MergeRefused::QueueRefused);
        }
        Ok(())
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
        let r = self.merge_async_once(repo, number, sha, method).await;
        self.name_refusal(repo, r).await
    }

    async fn merge_async_once(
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
        let Resolved { token, source } = self.merge_token(repo).await?;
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
        let resp = self
            .timed_send("merge_async", req)
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        self.reject(&source, status).await;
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
        let Resolved { token, source } = self.merge_token(repo).await?;
        let path = format!(
            "/repos/{}/{}/pulls/{number}/merge-async/{uuid}",
            repo.owner, repo.name
        );
        let req = self
            .http
            .get(format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()));
        let resp = self
            .timed_send("merge_result", req)
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
        drop(token);
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        self.reject(&source, status).await;
        if !status.is_success() {
            return Err(MergeRefused::Gh(classify(status, resp.headers(), now)));
        }
        parse_async_merge(read_json::<AsyncMergeResponse>(resp).await?, Some(uuid))
    }

    async fn merge_token(&self, repo: &RepoRef) -> Result<Resolved, MergeRefused> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(MergeRefused::NoAccess);
        }
        self.creds
            .resolve(repo, TokenPurpose::Merge)
            .await
            .map_err(|e| MergeRefused::Gh(cred_err(e)))?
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
        let Resolved { token, source } = self
            .creds
            .resolve(repo, purpose)
            .await
            .map_err(cred_err)?
            .ok_or(GhError::NoToken)?;
        let req = self
            .http
            .post(graphql_url(&self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({ "query": query, "variables": variables }));
        drop(token);
        let resp = self
            .timed_send("graphql", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        let status = resp.status();
        self.reject(&source, status).await;
        if !status.is_success() {
            return Err(classify(status, resp.headers(), now));
        }
        let bytes = resp.bytes().await.map_err(|_| GhError::Unreachable)?;
        serde_json::from_slice(&bytes).map_err(|_| GhError::Decode)
    }

    async fn graphql_as<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        query: &str,
        variables: serde_json::Value,
        poster: Poster,
    ) -> Result<T, GhError> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(GhError::NotFound);
        }
        let resolved = match poster {
            Poster::Write => self.creds.resolve(repo, TokenPurpose::Merge).await,
            Poster::Pat(ctx) => self.creds.resolve_pat(repo, &ctx).await,
        }
        .map_err(cred_err)?
        .ok_or(GhError::NoToken)?;
        let Resolved { token, source } = resolved;
        let req = self
            .http
            .post(graphql_url(&self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, format!("Bearer {}", token.expose()))
            .json(&serde_json::json!({"query":query,"variables":variables}));
        drop(token);
        let resp = self
            .timed_send("graphql", req)
            .await
            .map_err(|_| GhError::Unreachable)?;
        self.count(crate::metrics::GithubResult::Sent);
        let status = resp.status();
        let headers = resp.headers().clone();
        self.reject(&source, status).await;
        let now = self.clock.now();
        let bytes = resp.bytes().await.map_err(|_| GhError::Unreachable)?;
        if !status.is_success() {
            if status == StatusCode::FORBIDDEN
                && poster == Poster::Write
                && matches!(source, CredentialSource::App { .. })
                && rate_limit(status.as_u16(), &headers, &bytes, now).is_none()
            {
                return Err(GhError::MissingPullRequestWrite);
            }
            return Err(classify(status, &headers, now));
        }
        serde_json::from_slice(&bytes).map_err(|_| GhError::Decode)
    }

    /// Whether a merge token is configured for `repo` (it is not checked against GitHub until
    /// a merge is sent).
    /// Whether a merge credential exists for `repo`, without minting or opening one.
    pub async fn can_merge(&self, repo: &RepoRef) -> bool {
        matches!(
            self.creds.source_for(repo, TokenPurpose::Merge).await,
            Ok(Some(_))
        )
    }

    /// GitHub answered `status` to a request made with `source`: on a `401` the provider is
    /// told, so it drops a cached installation token or marks a stored token invalid, and
    /// the next request resolves again. The env tokens are unaffected.
    async fn reject(&self, source: &CredentialSource, status: StatusCode) {
        if status == StatusCode::UNAUTHORIZED {
            self.creds.report_unauthorized(source).await;
        }
    }

    /// Which credential reads `repo`, without minting or opening one (the poller scopes a
    /// credential failure to the repos it serves).
    pub async fn read_source(
        &self,
        repo: &RepoRef,
    ) -> Result<Option<CredentialSource>, CredentialError> {
        self.creds.source_for(repo, TokenPurpose::Read).await
    }

    /// Which credential writes `repo`, without minting or opening one (a refusal names it).
    pub async fn write_source(
        &self,
        repo: &RepoRef,
    ) -> Result<Option<CredentialSource>, CredentialError> {
        self.creds.source_for(repo, TokenPurpose::Merge).await
    }

    /// A 403 refusal names the credential when it is not the env merge token (whose words
    /// stay as they were).
    async fn name_refusal<T>(
        &self,
        repo: &RepoRef,
        result: Result<T, MergeRefused>,
    ) -> Result<T, MergeRefused> {
        match result {
            Err(MergeRefused::Forbidden) => {
                match self.creds.source_for(repo, TokenPurpose::Merge).await {
                    Ok(Some(
                        source
                        @ (CredentialSource::App { .. } | CredentialSource::StoredPat { .. }),
                    )) => Err(MergeRefused::ForbiddenBy {
                        credential: source.describe(),
                    }),
                    _ => Err(MergeRefused::Forbidden),
                }
            }
            other => other,
        }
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
        let r = self.merge_sync_once(repo, number, sha, method).await;
        self.name_refusal(repo, r).await
    }

    async fn merge_sync_once(
        &self,
        repo: &RepoRef,
        number: i64,
        sha: &str,
        method: MergeMethod,
    ) -> Result<MergeResult, MergeRefused> {
        if !plain_segment(&repo.owner) || !plain_segment(&repo.name) {
            return Err(MergeRefused::NoAccess);
        }
        let Resolved { token, source } = self
            .creds
            .resolve(repo, TokenPurpose::Merge)
            .await
            .map_err(|e| MergeRefused::Gh(cred_err(e)))?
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
        let resp = self
            .timed_send("merge_sync", req)
            .await
            .map_err(|_| MergeRefused::Gh(GhError::Unreachable))?;
        self.count(crate::metrics::GithubResult::Sent);
        let now = self.clock.now();
        self.read_rate(resp.headers());
        let status = resp.status();
        self.reject(&source, status).await;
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

    /// Stores the ETag of a result the caller has applied.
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

fn graphql_mutation_error(error: &GqlError) -> GhError {
    let message = error.message.to_ascii_lowercase();
    if error.kind.as_deref() == Some("FORBIDDEN")
        || message.contains("resource not accessible by integration")
        || message.contains("pull requests permission")
    {
        GhError::MissingPullRequestWrite
    } else {
        GhError::Graphql
    }
}

fn valid_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Log the same bounded refusal the engine records.
fn log_enqueue_refusal(repo: &RepoRef, node_id: &str, words: &str) {
    let words = crate::shared::protocol::defuse(words);
    eprintln!(
        "axl: enqueue of {}/{} ({node_id}) refused: {}",
        repo.owner,
        repo.name,
        words.escape_debug()
    );
}

/// Keep GitHub text to one line and out of Axle's protocol and ledger markers.
/// Drop credential-bearing tails before limiting the displayed reason.
fn admission_detail(message: &str) -> String {
    use crate::shared::protocol::{defuse, invisible};
    let clean: String = message
        .chars()
        .filter(|&c| !invisible(c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = line.to_ascii_lowercase();
    let cut = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "bearer ",
        "authorization:",
        "token=",
        "token:",
        "token ",
        "authorization=",
        "password:",
        "secret:",
        "password=",
        "secret=",
        "://",
    ]
    .iter()
    .filter_map(|prefix| lower.find(prefix))
    .min();
    let safe = match cut {
        Some(i) => format!("{}[redacted]", &line[..i]),
        None => line,
    };
    let safe = defuse(&safe).replace("[axl:", "(axl:");
    safe.chars().take(320).collect()
}

fn enqueue_refusal(errors: &[GqlError]) -> MergeRefused {
    // A stale head is never a refusal of the newly pushed commit.
    if errors.iter().any(|e| {
        let message = e.message.to_ascii_lowercase();
        message.contains("expected head")
            || message.contains("head oid")
            || message.contains("expectedheadoid")
    }) {
        return MergeRefused::HeadMoved;
    }
    // A generic pending message may accompany a more specific denial.
    for error in errors {
        let message = error.message.to_ascii_lowercase();
        let denied = matches!(
            error.kind.as_deref(),
            Some("FORBIDDEN" | "NOT_FOUND" | "UNAUTHORIZED")
        );
        let blocked = [
            "permission denied",
            "does not have permission",
            "do not have permission",
            "requires write permission",
            "not authorized",
            "not permitted",
            "forbidden",
            "branch rules require",
            "branch protection rule",
            "branch rules prohibit",
            "repository rules prohibit",
            "ruleset violation",
            "repository rule violation",
            "required approvals",
            "requires approval",
            "merge queue is disabled",
            "merge queue is not enabled",
            "merge queue is not configured",
            "merge queue is not supported",
            "merge queue is not allowed",
            "merge queue is not active",
            "does not have a merge queue",
        ]
        .iter()
        .any(|phrase| message.contains(phrase));
        if denied || blocked {
            let detail = admission_detail(&error.message);
            return if error.kind.as_deref() == Some("NOT_FOUND") {
                MergeRefused::NoAccess
            } else if !detail.is_empty() {
                MergeRefused::QueueBlocked(detail)
            } else {
                MergeRefused::Forbidden
            };
        }
    }
    errors
        .iter()
        .rev()
        .map(|e| admission_detail(&e.message))
        .find(|s| !s.is_empty())
        .map_or(MergeRefused::QueueRefused, MergeRefused::QueuePending)
}

/// Whether an async merge request's `failed` message says the base branch merges through a
/// merge queue, which takes no custom merge parameters (`sha`, `merge_method`): GitHub only
/// enqueues a bare request there, so the PR goes to the queue through GraphQL instead
/// (`enqueuePullRequest`, which keeps the head guard as `expectedHeadOid`).
pub fn queue_rejects_merge_params(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("merge queue") && (m.contains("merge params") || m.contains("merge parameters"))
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
pub(crate) fn next_page(link: &str) -> Option<u32> {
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
pub(crate) fn expiry_time(v: &str) -> Option<OffsetDateTime> {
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

/// The rate limit a 403 or 429 answer reports, if it reports one: the primary limit spent
/// (`x-ratelimit-remaining: 0`, until `x-ratelimit-reset`), a `retry-after`, or a secondary
/// limit named in the body (GitHub's message says "rate limit"). `None` for any other answer:
/// a 403 that is a refusal. Token checks use it so a limit is never read as a missing
/// permission.
pub(crate) fn rate_limit(
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
    now: OffsetDateTime,
) -> Option<GhError> {
    if !matches!(status, 403 | 429) {
        return None;
    }
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let exhausted = text("x-ratelimit-remaining").is_some_and(|v| v.trim() == "0");
    let retry_after = text("retry-after").and_then(|v| v.trim().parse::<i64>().ok());
    if exhausted {
        let until = text("x-ratelimit-reset")
            .and_then(unix_time)
            .unwrap_or(now + DEFAULT_PAUSE);
        return Some(GhError::RateLimited { until });
    }
    if let Some(secs) = retry_after {
        return Some(GhError::RateLimited {
            until: now + time::Duration::seconds(secs.max(1)),
        });
    }
    let said = String::from_utf8_lossy(body).to_ascii_lowercase();
    if status == 429 || said.contains("rate limit") {
        return Some(GhError::Secondary);
    }
    None
}

/// Our word for a failed status.
fn classify(status: StatusCode, headers: &HeaderMap, now: OffsetDateTime) -> GhError {
    match status.as_u16() {
        401 => GhError::Unauthorized,
        404 => GhError::NotFound,
        403 | 429 => rate_limit(status.as_u16(), headers, &[], now).unwrap_or(GhError::Secondary),
        code @ 500..=599 => GhError::Server(code),
        code => GhError::Unexpected(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn a_merge_queue_refusing_merge_params_is_recognised() {
        assert!(queue_rejects_merge_params(
            "Custom merge params are not supported when merging via a merge queue"
        ));
        assert!(!queue_rejects_merge_params("Merge conflict"));
        assert!(!queue_rejects_merge_params(
            "The merge queue removed the pull request"
        ));
    }

    #[test]
    fn enqueue_refusal_distinguishes_transient_queue_messages() {
        let refusal = |s: &str| {
            enqueue_refusal(&[GqlError {
                kind: None,
                message: s.into(),
            }])
        };
        for message in [
            "Pull request is still processing",
            "Pull request was not added to the merge queue",
            "Something went wrong",
        ] {
            assert_eq!(refusal(message), MergeRefused::QueuePending(message.into()));
        }
        assert!(matches!(
            refusal("Base branch rules require approval"),
            MergeRefused::QueueBlocked(_)
        ));
        assert_eq!(
            enqueue_refusal(&[GqlError {
                kind: Some("NOT_FOUND".into()),
                message: "Resource not found".into(),
            }]),
            MergeRefused::NoAccess
        );
        assert_eq!(
            refusal("Expected head oid changed"),
            MergeRefused::HeadMoved
        );
        assert_eq!(refusal(""), MergeRefused::QueueRefused);
        assert_eq!(
            admission_detail("Oops\nAuthorization: Bearer abc"),
            "Oops [redacted]"
        );
        assert_eq!(admission_detail(&"é".repeat(400)).chars().count(), 320);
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
