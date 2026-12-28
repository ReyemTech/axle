//! The GitHub transport: one credential's requests, bounded in flight, classified into
//! `ObserveError`s, backed off after a limit and held to the engine's share of the rate
//! budget. No token text leaves this module: errors carry status codes and header values
//! GitHub sent, never the `Authorization` header.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, LINK, USER_AGENT,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use time::{Duration, OffsetDateTime};
use tokio::sync::Semaphore;

use crate::clock::Clock;
use crate::delivery::engine::ObserveError;
use crate::delivery::engine::budget::{BudgetPercents, EffectivePercent};
use crate::delivery::engine::source::{self, BudgetClass};
use crate::delivery::github::client::{REQUEST_TIMEOUT, graphql_url, next_page};
use crate::delivery::github::credentials::{CredentialError, GithubCredentials, TokenPurpose};
use crate::delivery::links::RepoRef;
use crate::store::ReadPath;

/// How long a secondary limit without a `Retry-After`, or a GraphQL `RATE_LIMITED`, waits.
const DEFAULT_BACKOFF: Duration = Duration::seconds(60);
const REST_API_VERSION: &str = "2022-11-28";
/// The bytes of REST answers kept for conditional requests, across all credentials.
pub const ETAG_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// A REST answer kept for its ETag: sent back as `If-None-Match`, and its body and `Link`
/// header stand in for the answer when GitHub says 304 Not Modified.
#[derive(Clone)]
struct Cached {
    etag: HeaderValue,
    body: Bytes,
    link: Option<HeaderValue>,
}

/// A least-recently-used map of REST answers keyed by (credential key, URL), held to a byte
/// cap. Keyed per credential because GitHub varies ETags on `Authorization`.
struct EtagCache {
    cap: usize,
    bytes: usize,
    tick: u64,
    entries: HashMap<(String, String), (u64, Cached)>,
    /// Last use → key, oldest first.
    order: BTreeMap<u64, (String, String)>,
}

impl EtagCache {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            bytes: 0,
            tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn size(key: &(String, String), c: &Cached) -> usize {
        key.0.len()
            + key.1.len()
            + c.etag.len()
            + c.body.len()
            + c.link.as_ref().map_or(0, |l| l.len())
    }

    fn get(&mut self, key: &(String, String)) -> Option<Cached> {
        self.tick += 1;
        let (used, c) = self.entries.get_mut(key)?;
        self.order.remove(used);
        *used = self.tick;
        self.order.insert(self.tick, key.clone());
        Some(c.clone())
    }

    fn remove(&mut self, key: &(String, String)) {
        if let Some((used, c)) = self.entries.remove(key) {
            self.order.remove(&used);
            self.bytes -= Self::size(key, &c);
        }
    }

    /// Keeps `c`, evicting the least recently used answers past the cap; one larger than
    /// the whole cap is not kept.
    fn put(&mut self, key: (String, String), c: Cached) {
        self.remove(&key);
        let size = Self::size(&key, &c);
        if size > self.cap {
            return;
        }
        while self.bytes + size > self.cap {
            let Some((_, old)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, oc)) = self.entries.remove(&old) {
                self.bytes -= Self::size(&old, &oc);
            }
        }
        self.tick += 1;
        self.bytes += size;
        self.order.insert(self.tick, key.clone());
        self.entries.insert(key, (self.tick, c));
    }
}

/// A GraphQL answer: `data` and the `errors` GitHub reports beside it.
#[derive(Debug, Deserialize)]
pub struct GqlEnvelope<T> {
    pub data: Option<T>,
    #[serde(default)]
    pub errors: Vec<GqlError>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GqlError {
    #[serde(default)]
    pub message: String,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(default)]
    pub path: Vec<serde_json::Value>,
}

/// The engine's share of one budget window. A window is one reset time.
///
/// A request reserves one unit before it is sent and holds it until its cost is charged,
/// so concurrent requests cannot all pass the check on the last unit of the share.
#[derive(Debug, Clone)]
pub struct ShareBudget {
    percent: u8,
    reset: Option<OffsetDateTime>,
    start_remaining: Option<u32>,
    spent: u32,
    /// The part of `spent` charged to background reads (`BudgetClass::Background`).
    spent_background: u32,
    /// Units held by requests in flight; they outlive a window change.
    reserved: u32,
}

impl ShareBudget {
    pub fn new(percent: u8) -> Self {
        Self {
            percent,
            reset: None,
            start_remaining: None,
            spent: 0,
            spent_background: 0,
            reserved: 0,
        }
    }

    /// A new reset time starts a new window.
    pub fn observe(&mut self, remaining: u32, reset: OffsetDateTime) {
        if self.reset != Some(reset) {
            self.reset = Some(reset);
            self.start_remaining = Some(remaining);
            self.spent = 0;
            self.spent_background = 0;
        }
    }

    /// Spends `cost`, counted against `class`.
    pub fn spend(&mut self, cost: u32, class: BudgetClass) {
        self.spent = self.spent.saturating_add(cost);
        if class == BudgetClass::Background {
            self.spent_background = self.spent_background.saturating_add(cost);
        }
    }

    /// Reserves one unit for a request about to be sent, if the share `allows` it.
    pub fn reserve(
        &mut self,
        now: OffsetDateTime,
        class: BudgetClass,
    ) -> Result<(), OffsetDateTime> {
        self.allows(now, class)?;
        self.reserved = self.reserved.saturating_add(1);
        Ok(())
    }

    /// Changes the share to `percent` of the window's start (1 to 100) from the next check
    /// on; what is spent and reserved stays counted.
    pub fn set_percent(&mut self, percent: u8) {
        self.percent = percent.clamp(1, 100);
    }

    /// Returns a unit `reserve` took, once its request is charged or failed unsent.
    pub fn release(&mut self) {
        self.reserved = self.reserved.saturating_sub(1);
    }

    /// The share as the Engine page shows it, for `api` (`graphql` or `rest`).
    pub fn view(&self, api: &'static str) -> crate::delivery::engine::status::ShareView {
        crate::delivery::engine::status::ShareView {
            api,
            percent: self.percent,
            window_reset: self.reset,
            window_start: self.start_remaining,
            share: self.start_remaining.map(|s| {
                u32::try_from(u64::from(s) * u64::from(self.percent) / 100).unwrap_or(u32::MAX)
            }),
            spent: self.spent,
            spent_background: self.spent_background,
            reserved: self.reserved,
        }
    }

    /// `Ok` while the part of the share `class` may use (`BudgetClass::cap`), counting
    /// reserved units, is not used up, nothing is known yet, or the window's reset has
    /// passed; `Err(reset)` otherwise.
    pub fn allows(&self, now: OffsetDateTime, class: BudgetClass) -> Result<(), OffsetDateTime> {
        let (Some(start), Some(reset)) = (self.start_remaining, self.reset) else {
            return Ok(());
        };
        if now >= reset {
            return Ok(());
        }
        let share = class.cap(u64::from(start) * u64::from(self.percent) / 100);
        if u64::from(self.spent) + u64::from(self.reserved) < share {
            Ok(())
        } else {
            Err(reset)
        }
    }
}

#[derive(Debug)]
struct CredState {
    /// The limit error to repeat, without sending, until its `until` passes.
    backoff: Option<ObserveError>,
    graphql: Option<ShareBudget>,
    rest: Option<ShareBudget>,
    /// REST requests sent with `If-None-Match`, and those GitHub answered 304 (free).
    conditional: u64,
    free_answers: u64,
}

#[derive(Clone, Copy)]
enum Api {
    Graphql,
    Rest,
}

/// One credential's requests: its in-flight permits, backoff and budget share. Each
/// resolved credential (an App installation, a stored or env token) has its own, so a limit
/// on one never holds back another.
struct Lane {
    permits: Semaphore,
    state: Mutex<CredState>,
}

impl Lane {
    fn state(&self) -> std::sync::MutexGuard<'_, CredState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Spends `cost` of the share for `api`.
    fn charge(&self, api: Api, cost: u32) {
        if let Some(b) = Transport::budget_mut(&mut self.state(), api) {
            b.spend(cost, source::class());
        }
    }

    /// A rate or secondary limit backs this credential off.
    fn note_limit(&self, err: &ObserveError) {
        if matches!(
            err,
            ObserveError::RateLimited { .. } | ObserveError::SecondaryLimit { .. }
        ) {
            self.state().backoff = Some(err.clone());
        }
    }

    fn observe_graphql_rate(&self, rate: &serde_json::Value) {
        let cost = rate.get("cost").and_then(|v| v.as_u64()).unwrap_or(1);
        let remaining = rate.get("remaining").and_then(|v| v.as_u64());
        let reset = rate.get("resetAt").and_then(|v| v.as_str()).and_then(|s| {
            OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
        });
        let mut st = self.state();
        if let Some(b) = st.graphql.as_mut() {
            b.spend(u32::try_from(cost).unwrap_or(u32::MAX), source::class());
            if let (Some(remaining), Some(reset)) = (remaining, reset) {
                b.observe(u32::try_from(remaining).unwrap_or(u32::MAX), reset);
            }
        }
    }

    /// Reads the window from `x-ratelimit-*` headers.
    fn observe_headers(&self, api: Api, headers: &HeaderMap) {
        let (Some(remaining), Some(reset)) = (
            header_num(headers, "x-ratelimit-remaining"),
            header_num(headers, "x-ratelimit-reset").and_then(unix),
        ) else {
            return;
        };
        if let Some(b) = Transport::budget_mut(&mut self.state(), api) {
            b.observe(u32::try_from(remaining).unwrap_or(u32::MAX), reset);
        }
    }

    /// A REST answer costs one request; its headers say where the window stands.
    fn observe_rest_rate(&self, headers: &HeaderMap) {
        self.charge(Api::Rest, 1);
        self.observe_headers(Api::Rest, headers);
    }

    /// The backoff, then the budget share at `percent` (the part the current read's
    /// `source::class` may use): errors without sending, or reserves one unit of the share
    /// under the same lock as the check.
    fn precheck(
        self: &Arc<Self>,
        api: Api,
        now: OffsetDateTime,
        percent: u8,
    ) -> Result<Reservation, ObserveError> {
        let mut st = self.state();
        if let Some(err) = &st.backoff
            && err.until().is_some_and(|u| u > now)
        {
            return Err(err.clone());
        }
        if let Some(b) = Transport::budget_mut(&mut st, api) {
            b.set_percent(percent);
            b.reserve(now, source::class())
                .map_err(|until| ObserveError::BudgetCapped { until })?;
        }
        Ok(Reservation {
            lane: self.clone(),
            api,
        })
    }
}

/// One budget unit held for a request in flight, returned when dropped: after the answer
/// is charged, or on any error, timeout or cancellation before that.
struct Reservation {
    lane: Arc<Lane>,
    api: Api,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(b) = Transport::budget_mut(&mut self.lane.state(), self.api) {
            b.release();
        }
    }
}

/// How long a credential that stopped answering still counts for `Transport::token_expires`.
const EXPIRY_IN_USE: time::Duration = time::Duration::days(1);

/// One credential's expiry as GitHub last said it (`None`: it does not expire), its
/// description, and when it last answered.
struct CredExpiry {
    name: String,
    at: Option<OffsetDateTime>,
    last: OffsetDateTime,
}

pub struct Transport {
    http: reqwest::Client,
    api_url: String,
    creds: Arc<dyn GithubCredentials>,
    concurrency: usize,
    budget_percent: Option<u8>,
    /// Each repository's `delivery.github_budget_percent`, which the runner refreshes; a
    /// lane's share takes the percent of the repositories its credential served
    /// (`budget::BudgetPercents::for_repos`) on each reserve.
    percents: Mutex<BudgetPercents>,
    /// One lane per resolved credential, keyed by its `CredentialSource::key`.
    lanes: Mutex<HashMap<String, Arc<Lane>>>,
    /// The key of the credential that served each repository's latest request.
    served_by: Mutex<HashMap<String, String>>,
    /// The short name of that credential, for error words.
    served_names: Mutex<HashMap<String, String>>,
    /// Each credential's description, expiry and when it last answered, keyed like `lanes`,
    /// from its latest `github-authentication-token-expiration` (`None`: it does not expire).
    token_expires: Mutex<HashMap<String, CredExpiry>>,
    /// REST answers with an ETag, for conditional requests.
    etags: Mutex<EtagCache>,
    clock: Arc<dyn Clock>,
    /// Times each request into `axl_github_request_seconds{endpoint}`, when set.
    pub(super) metrics: Option<Arc<crate::metrics::Metrics>>,
}

impl Transport {
    pub fn new(
        api_url: String,
        creds: Arc<dyn GithubCredentials>,
        clock: Arc<dyn Clock>,
        concurrency: usize,
        budget_percent: Option<u8>,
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
            concurrency: concurrency.max(1),
            budget_percent,
            percents: Mutex::new(BudgetPercents::uniform(
                budget_percent.unwrap_or(crate::settings::DEFAULT_GITHUB_BUDGET_PERCENT),
            )),
            lanes: Mutex::new(HashMap::new()),
            served_by: Mutex::new(HashMap::new()),
            served_names: Mutex::new(HashMap::new()),
            token_expires: Mutex::new(HashMap::new()),
            etags: Mutex::new(EtagCache::new(ETAG_CACHE_BYTES)),
            clock,
            metrics: None,
        }
    }

    /// Sends `req`, timed under `api`'s label (`graphql` or `rest`) when metrics are set.
    async fn timed_send(
        &self,
        api: Api,
        req: reqwest::RequestBuilder,
    ) -> reqwest::Result<reqwest::Response> {
        let started = std::time::Instant::now();
        let resp = req.send().await;
        if let Some(m) = &self.metrics {
            let endpoint = match api {
                Api::Graphql => "graphql",
                Api::Rest => "rest",
            };
            m.github_request_seconds(endpoint, started.elapsed());
        }
        resp
    }

    /// The GitHub API base URL this transport talks to.
    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    /// Replaces the ETag cache with an empty one of `cap` bytes (tests, embedders).
    pub fn with_etag_cap(self, cap: usize) -> Self {
        *self.etags.lock().unwrap_or_else(|e| e.into_inner()) = EtagCache::new(cap);
        self
    }

    /// The lane of the credential keyed `key`, made on first use.
    fn lane(&self, key: &str) -> Arc<Lane> {
        self.lanes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_insert_with(|| {
                Arc::new(Lane {
                    permits: Semaphore::new(self.concurrency),
                    state: Mutex::new(CredState {
                        backoff: None,
                        graphql: self.budget_percent.map(ShareBudget::new),
                        rest: self.budget_percent.map(ShareBudget::new),
                        conditional: 0,
                        free_answers: 0,
                    }),
                })
            })
            .clone()
    }

    /// Replaces the percents each lane's share follows, from the next request on.
    pub fn set_percents(&self, percents: BudgetPercents) {
        *self.percents.lock().unwrap_or_else(|e| e.into_inner()) = percents;
    }

    /// The percent of the credential keyed `cred_key`: from the repositories it served last.
    fn percent_for(&self, cred_key: &str) -> EffectivePercent {
        let repos: Vec<String> = self
            .served_by
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, k)| k.as_str() == cred_key)
            .map(|(r, _)| r.clone())
            .collect();
        self.percents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .for_repos(repos.iter().map(String::as_str))
    }

    /// The soonest expiry among the credentials serving a repository now that answered in
    /// the last `EXPIRY_IN_USE` (a repository no longer delivered stops counting then), with
    /// that credential's description, as GitHub last said: `Some(None)` when none of them
    /// expires, `None` before any successful answer.
    pub fn token_expires(&self) -> Option<Option<(OffsetDateTime, String)>> {
        let serving: std::collections::HashSet<String> = self
            .served_by
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let known = self.token_expires.lock().unwrap_or_else(|e| e.into_inner());
        if known.is_empty() {
            return None;
        }
        let since = self.clock.now() - EXPIRY_IN_USE;
        // All aged out: `Some(None)`, so the stored expiry is cleared.
        Some(
            known
                .iter()
                .filter(|(k, c)| serving.contains(*k) && c.last >= since)
                .filter_map(|(_, c)| c.at.map(|at| (at, c.name.clone())))
                .min(),
        )
    }

    /// The key (`CredentialSource::key`) of the credential that served `repo`'s latest
    /// request (`unknown` before any): what a snapshot records as `observed_with`.
    pub fn served_by(&self, repo: &RepoRef) -> String {
        self.served_by
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&repo_key(repo))
            .cloned()
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// One GraphQL POST with the repo's read credential, holding one permit of its lane.
    pub async fn graphql<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        query: &str,
        vars: serde_json::Value,
    ) -> Result<T, ObserveError> {
        let body = serde_json::json!({ "query": query, "variables": vars });
        let url = graphql_url(&self.api_url);
        // The reservation is held until the answer's cost is charged below.
        let (_, bytes, reservation) = self
            .send(repo, Api::Graphql, None, None, |http| {
                http.post(&url).json(&body)
            })
            .await?;
        let lane = reservation.lane.clone();
        let envelope: GqlEnvelope<serde_json::Value> = match serde_json::from_slice(&bytes) {
            Ok(e) => e,
            Err(_) => {
                lane.charge(Api::Graphql, 1);
                return Err(ObserveError::Decode);
            }
        };
        let now = self.clock.now();
        match envelope.data.as_ref().and_then(|d| d.get("rateLimit")) {
            Some(rate) => lane.observe_graphql_rate(rate),
            None => lane.charge(Api::Graphql, 1),
        }
        drop(reservation);
        // `repository.pullRequest(number:)` for a PR the repository does not have is
        // `NOT_FOUND` beside `null` data: answered as that `null`, so the caller tells a
        // missing PR from a missing repository. Any other error is an error.
        let nested_missing = envelope.data.is_some()
            && envelope.errors.iter().all(|e| {
                e.kind.as_deref() == Some("NOT_FOUND")
                    && e.path
                        == [
                            serde_json::json!("repository"),
                            serde_json::json!("pullRequest"),
                        ]
            });
        if !envelope.errors.is_empty() && !nested_missing {
            let err = classify_graphql(&envelope.errors, now);
            lane.note_limit(&err);
            let name = self.served_name(repo);
            return Err(err.with_credential(&name));
        }
        let data = envelope.data.ok_or(ObserveError::Decode)?;
        serde_json::from_value(data).map_err(|_| ObserveError::Decode)
    }

    /// One REST GET, holding one permit of the repo's lane: the body and the `Link` header's
    /// next page.
    pub async fn rest_get<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
    ) -> Result<(T, Option<u32>), ObserveError> {
        let url = format!("{}{}", self.api_url, path_and_query);
        let (headers, bytes, _reservation) = self
            .send(repo, Api::Rest, Some(&url), None, |http| {
                http.get(&url)
                    .header("X-GitHub-Api-Version", REST_API_VERSION)
            })
            .await?;
        let next = headers
            .get("link")
            .and_then(|v| v.to_str().ok())
            .and_then(next_page);
        let body = serde_json::from_slice(&bytes).map_err(|_| ObserveError::Decode)?;
        Ok((body, next))
    }

    /// Reads a public resource with the configured credential when available, otherwise
    /// anonymously. Anonymous responses share the ETag cache under a distinct identity.
    pub async fn rest_get_public<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
    ) -> Result<(T, Option<u32>), ObserveError> {
        self.rest_get_public_bounded_inner(repo, path_and_query, None)
            .await
    }

    /// Reads a public resource while limiting the response body before it is buffered.
    pub async fn rest_get_public_bounded<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
        max_body_bytes: usize,
    ) -> Result<(T, Option<u32>), ObserveError> {
        self.rest_get_public_bounded_inner(repo, path_and_query, Some(max_body_bytes))
            .await
    }

    async fn rest_get_public_bounded_inner<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
        max_body_bytes: Option<usize>,
    ) -> Result<(T, Option<u32>), ObserveError> {
        let url = format!("{}{}", self.api_url, path_and_query);
        match self
            .send(repo, Api::Rest, Some(&url), max_body_bytes, |http| {
                http.get(&url)
                    .header("X-GitHub-Api-Version", REST_API_VERSION)
            })
            .await
        {
            Ok((headers, bytes, _reservation)) => {
                let next = headers
                    .get(LINK)
                    .and_then(|v| v.to_str().ok())
                    .and_then(next_page);
                let body = serde_json::from_slice(&bytes).map_err(|_| ObserveError::Decode)?;
                Ok((body, next))
            }
            Err(ObserveError::NoCredential) => {
                let cred_key = "anonymous".to_string();
                let repo_key = repo_key(repo);
                self.served_by
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(repo_key.clone(), cred_key.clone());
                self.served_names
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(repo_key, "anonymous".to_string());
                let lane = self.lane(&cred_key);
                let _permit = lane
                    .permits
                    .acquire()
                    .await
                    .map_err(|_| ObserveError::Transient("transport closed".into()))?;
                let percent = self.percent_for(&cred_key).percent;
                let _reservation = lane.precheck(Api::Rest, self.clock.now(), percent)?;
                let key = ("anonymous".to_string(), url.clone());
                let cached = self
                    .etags
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key);
                let mut request = self
                    .http
                    .get(&url)
                    .header(ACCEPT, "application/vnd.github+json")
                    .header(USER_AGENT, "axle")
                    .header("X-GitHub-Api-Version", REST_API_VERSION);
                if let Some(c) = &cached {
                    request = request.header(IF_NONE_MATCH, c.etag.clone());
                    lane.state().conditional += 1;
                }
                let response = self.timed_send(Api::Rest, request).await.map_err(|e| {
                    if !e.is_connect() {
                        lane.charge(Api::Rest, 1);
                    }
                    ObserveError::Transient(
                        if e.is_timeout() {
                            "request timed out"
                        } else if e.is_connect() {
                            "connection failed"
                        } else {
                            "request failed"
                        }
                        .into(),
                    )
                })?;
                let status = response.status();
                let headers = response.headers().clone();
                if status == reqwest::StatusCode::NOT_MODIFIED
                    && let Some(c) = cached
                {
                    lane.observe_headers(Api::Rest, &headers);
                    lane.state().free_answers += 1;
                    if max_body_bytes.is_some_and(|max| c.body.len() > max) {
                        return Err(ObserveError::Decode);
                    }
                    let next = c
                        .link
                        .as_ref()
                        .and_then(|v| v.to_str().ok())
                        .and_then(next_page);
                    let body = serde_json::from_slice(&c.body).map_err(|_| ObserveError::Decode)?;
                    source::note_read(ReadPath::Rest304);
                    return Ok((body, next));
                }
                lane.observe_rest_rate(&headers);
                let mut response = response;
                let bytes = if let Some(max) = max_body_bytes {
                    if response
                        .content_length()
                        .is_some_and(|size| size > max as u64)
                    {
                        return Err(ObserveError::Decode);
                    }
                    let mut body = Vec::new();
                    while let Some(chunk) = response
                        .chunk()
                        .await
                        .map_err(|_| ObserveError::Transient("response body failed".into()))?
                    {
                        if body.len().saturating_add(chunk.len()) > max {
                            return Err(ObserveError::Decode);
                        }
                        body.extend_from_slice(&chunk);
                    }
                    bytes::Bytes::from(body)
                } else {
                    response
                        .bytes()
                        .await
                        .map_err(|_| ObserveError::Transient("response body failed".into()))?
                };
                if !status.is_success() {
                    let err = classify(status.as_u16(), &headers, &bytes, self.clock.now());
                    lane.note_limit(&err);
                    return Err(err);
                }
                if let Some(etag) = headers.get(ETAG).cloned() {
                    self.etags.lock().unwrap_or_else(|e| e.into_inner()).put(
                        key,
                        Cached {
                            etag,
                            body: bytes.clone(),
                            link: headers.get(LINK).cloned(),
                        },
                    );
                }
                let next = headers
                    .get(LINK)
                    .and_then(|v| v.to_str().ok())
                    .and_then(next_page);
                let body = serde_json::from_slice(&bytes).map_err(|_| ObserveError::Decode)?;
                source::note_read(ReadPath::Rest);
                Ok((body, next))
            }
            Err(error) => Err(error),
        }
    }

    /// One budget-accounted REST GET for a bounded text patch response.
    pub async fn rest_text(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
        max_bytes: usize,
    ) -> Result<String, ObserveError> {
        let url = format!("{}{}", self.api_url, path_and_query);
        let (_, bytes, _reservation) = self
            .send(repo, Api::Rest, Some(&url), Some(max_bytes), |http| {
                http.get(&url)
                    .header("X-GitHub-Api-Version", REST_API_VERSION)
                    .header("Accept", "application/vnd.github.patch")
            })
            .await?;
        String::from_utf8(bytes.to_vec()).map_err(|_| ObserveError::Decode)
    }

    /// The short name (`App`, `AXL_GITHUB_TOKEN`) of the credential that served `repo` last.
    fn served_name(&self, repo: &RepoRef) -> String {
        self.served_names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&repo_key(repo))
            .cloned()
            .unwrap_or_default()
    }

    /// The shared request path: resolve the repo's read credential, wait for a permit of its
    /// lane, honour the lane's backoff and reserve a unit of its budget, send, and classify
    /// a non-2xx answer (naming the credential on a 401 or a missing permission). The
    /// caller holds the returned reservation until it has charged the answer's cost.
    ///
    /// With `cache_url` (a REST GET), an answer kept for that URL and credential is asked
    /// for with `If-None-Match`; a 304 returns it, uncharged (GitHub does not count it).
    async fn send(
        &self,
        repo: &RepoRef,
        api: Api,
        cache_url: Option<&str>,
        max_body_bytes: Option<usize>,
        build: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<(HeaderMap, Bytes, Reservation), ObserveError> {
        let resolved = match self.creds.resolve(repo, TokenPurpose::Read).await {
            Ok(Some(r)) => r,
            Ok(None) => return Err(ObserveError::NoCredential),
            Err(CredentialError::Unavailable) => {
                return Err(ObserveError::Transient("credentials unavailable".into()));
            }
            Err(e) => {
                return Err(ObserveError::Credential {
                    class: e.class(),
                    message: e.to_string(),
                });
            }
        };
        let source = resolved.source;
        let cred_key = source.key();
        let name = source.short();
        let described = source.describe();
        {
            let key = repo_key(repo);
            self.served_by
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key.clone(), cred_key.clone());
            self.served_names
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, name.clone());
        }
        let lane = self.lane(&cred_key);
        let _permit = lane
            .permits
            .acquire()
            .await
            .map_err(|_| ObserveError::Transient("transport closed".into()))?;
        // Resolved once the permit is held, so a request that waited for it does not apply
        // a percent from before a change made meanwhile.
        let percent = self.percent_for(&cred_key).percent;
        let reservation = lane.precheck(api, self.clock.now(), percent)?;
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", resolved.token.expose()))
            .map_err(|_| ObserveError::InvalidCredential {
                credential: name.clone(),
            })?;
        auth.set_sensitive(true);
        drop(resolved.token);
        let cache_key = cache_url.map(|u| (cred_key.clone(), u.to_string()));
        let cached = cache_key
            .as_ref()
            .and_then(|k| self.etags.lock().unwrap_or_else(|e| e.into_inner()).get(k));
        let mut req = build(&self.http)
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, auth);
        if let Some(c) = &cached {
            req = req.header(IF_NONE_MATCH, c.etag.clone());
            lane.state().conditional += 1;
        }
        let resp = self.timed_send(api, req).await.map_err(|e| {
            // A request that may have reached GitHub (a timeout, a dropped connection) is
            // charged, so failures cannot free the share they may have spent; one that never
            // connected is not.
            if !e.is_connect() {
                lane.charge(api, 1);
            }
            // The reqwest error can carry the URL; keep only its kind.
            ObserveError::Transient(
                if e.is_timeout() {
                    "request timed out"
                } else if e.is_connect() {
                    "connection failed"
                } else {
                    "request failed"
                }
                .into(),
            )
        })?;
        let status = resp.status();
        let mut headers = resp.headers().clone();
        let not_modified = status == reqwest::StatusCode::NOT_MODIFIED && cached.is_some();
        // Each authenticated answer says whether the credential expires: one without the
        // header (a token replaced by one that does not expire) clears what an earlier one
        // reported.
        // A 304 need not repeat the header, so one without it keeps what was known (and
        // still counts as an answer).
        if status.is_success() || not_modified {
            let now = self.clock.now();
            let mut known = self.token_expires.lock().unwrap_or_else(|e| e.into_inner());
            let header = headers.contains_key("github-authentication-token-expiration");
            match known.get_mut(&cred_key) {
                Some(c) if not_modified && !header => c.last = now,
                _ if not_modified && !header => {}
                _ => {
                    known.insert(
                        cred_key.clone(),
                        CredExpiry {
                            name: described.clone(),
                            at: header_str(&headers, "github-authentication-token-expiration")
                                .and_then(crate::delivery::github::client::expiry_time),
                            last: now,
                        },
                    );
                }
            }
        }
        // GitHub charges quota for every answer, failed or not, except a 304 to a
        // conditional request: that one only says where the window stands.
        if let Some(c) = cached.filter(|_| not_modified) {
            lane.observe_headers(api, &headers);
            lane.state().free_answers += 1;
            if max_body_bytes.is_some_and(|max| c.body.len() > max) {
                return Err(ObserveError::Decode);
            }
            source::note_read(ReadPath::Rest304);
            // A `Link` or `ETag` on the 304 itself is the current one, and is kept for the
            // next 304; otherwise the kept one stands in for it.
            let fresh = Cached {
                etag: headers.get(ETAG).cloned().unwrap_or(c.etag),
                link: headers.get(LINK).cloned().or(c.link),
                body: c.body,
            };
            if let Some(key) = cache_key
                && (headers.contains_key(LINK) || headers.contains_key(ETAG))
            {
                self.etags
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .put(key, fresh.clone());
            }
            if let Some(link) = fresh.link {
                headers.insert(LINK, link);
            }
            return Ok((headers, fresh.body, reservation));
        }
        if matches!(api, Api::Rest) {
            lane.observe_rest_rate(&headers);
        } else if !status.is_success() {
            lane.charge(api, 1);
            lane.observe_headers(api, &headers);
        }
        if max_body_bytes
            .is_some_and(|max| resp.content_length().is_some_and(|size| size > max as u64))
        {
            return Err(ObserveError::Decode);
        }
        let bytes = if let Some(max) = max_body_bytes {
            let mut response = resp;
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| ObserveError::Transient("response body failed".into()))?
            {
                if body.len().saturating_add(chunk.len()) > max {
                    return Err(ObserveError::Decode);
                }
                body.extend_from_slice(&chunk);
            }
            Bytes::from(body)
        } else {
            resp.bytes().await.map_err(|_| {
                // A GraphQL success is charged from its body, which is lost: charge one here.
                if matches!(api, Api::Graphql) && status.is_success() {
                    lane.charge(api, 1);
                }
                ObserveError::Transient("response body failed".into())
            })?
        };
        if !status.is_success() {
            let err = classify(status.as_u16(), &headers, &bytes, self.clock.now());
            lane.note_limit(&err);
            if matches!(err, ObserveError::InvalidCredential { .. }) {
                self.creds.report_unauthorized(&source).await;
            }
            return Err(err.with_credential(&name));
        }
        if let Some(key) = cache_key {
            let mut etags = self.etags.lock().unwrap_or_else(|e| e.into_inner());
            match headers.get(ETAG) {
                Some(etag) => etags.put(
                    key,
                    Cached {
                        etag: etag.clone(),
                        body: bytes.clone(),
                        link: headers.get(LINK).cloned(),
                    },
                ),
                None => etags.remove(&key),
            }
        }
        source::note_read(match api {
            Api::Graphql => ReadPath::Graphql,
            Api::Rest => ReadPath::Rest,
        });
        Ok((headers, bytes, reservation))
    }

    /// Each credential lane's budget use, ordered by label: the GraphQL then the REST share
    /// (those that exist), and the backoff while it has not ended by this transport's clock.
    /// Labels only, never token text.
    pub fn budgets(&self) -> Vec<crate::delivery::engine::status::CredentialBudget> {
        let now = self.clock.now();
        let lanes: Vec<(String, Arc<Lane>)> = self
            .lanes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut out: Vec<_> = lanes
            .into_iter()
            .map(|(label, lane)| {
                let setting = self
                    .budget_percent
                    .is_some()
                    .then(|| self.percent_for(&label));
                let mut guard = lane.state();
                let st = &mut *guard;
                if let Some(p) = &setting {
                    for b in [st.graphql.as_mut(), st.rest.as_mut()]
                        .into_iter()
                        .flatten()
                    {
                        b.set_percent(p.percent);
                    }
                }
                let mut shares = Vec::new();
                if let Some(b) = &st.graphql {
                    shares.push(b.view("graphql"));
                }
                if let Some(b) = &st.rest {
                    shares.push(b.view("rest"));
                }
                let backoff = st
                    .backoff
                    .as_ref()
                    .and_then(|e| e.until().filter(|u| *u > now).map(|u| (e.class(), u)));
                crate::delivery::engine::status::CredentialBudget {
                    credential: label,
                    shares,
                    backoff,
                    setting,
                    conditional: st.conditional,
                    free_answers: st.free_answers,
                }
            })
            .collect();
        out.sort_by(|a, b| a.credential.cmp(&b.credential));
        out
    }

    fn budget_mut(st: &mut CredState, api: Api) -> Option<&mut ShareBudget> {
        match api {
            Api::Graphql => st.graphql.as_mut(),
            Api::Rest => st.rest.as_mut(),
        }
    }
}

fn repo_key(repo: &RepoRef) -> String {
    format!("{}/{}", repo.owner, repo.name).to_ascii_lowercase()
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

fn header_num(headers: &HeaderMap, name: &str) -> Option<i64> {
    header_str(headers, name)?.parse().ok()
}

fn unix(secs: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp(secs).ok()
}

/// Classifies a non-2xx answer. 401 is a rejected credential, 404 no such thing; on 403
/// and 429 an exhausted `x-ratelimit-remaining` is the primary limit, `Retry-After` or a
/// "secondary rate limit" body the secondary one, and anything else a missing permission
/// (a 429 with no hint waits like a secondary limit).
pub fn classify(
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
    now: OffsetDateTime,
) -> ObserveError {
    match status {
        401 => ObserveError::InvalidCredential {
            credential: String::new(),
        },
        404 => ObserveError::NotFound,
        403 | 429 => {
            if header_str(headers, "x-ratelimit-remaining") == Some("0") {
                let until = header_num(headers, "x-ratelimit-reset")
                    .and_then(unix)
                    .unwrap_or(now + DEFAULT_BACKOFF);
                return ObserveError::RateLimited { until };
            }
            if let Some(secs) = header_num(headers, "retry-after") {
                return ObserveError::SecondaryLimit {
                    until: now + Duration::seconds(secs.clamp(0, 86_400)),
                };
            }
            let text = String::from_utf8_lossy(body).to_ascii_lowercase();
            if text.contains("secondary rate limit") || status == 429 {
                return ObserveError::SecondaryLimit {
                    until: now + DEFAULT_BACKOFF,
                };
            }
            ObserveError::MissingPermission {
                credential: String::new(),
                permission: header_str(headers, "x-accepted-github-permissions")
                    .map(str::to_string),
            }
        }
        500..=599 => ObserveError::Transient(format!("HTTP {status}")),
        _ => ObserveError::Query {
            messages: vec![format!("HTTP {status}")],
        },
    }
}

/// A `FORBIDDEN` error is a missing permission (naming the field path), `NOT_FOUND` a
/// repository the credential cannot see (`NotFound`), `RATE_LIMITED` a primary limit;
/// anything else is a rejected query.
pub fn classify_graphql(errors: &[GqlError], now: OffsetDateTime) -> ObserveError {
    if let Some(e) = errors
        .iter()
        .find(|e| e.kind.as_deref() == Some("FORBIDDEN"))
    {
        let path: Vec<String> = e
            .path
            .iter()
            .map(|p| match p {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect();
        return ObserveError::MissingPermission {
            credential: String::new(),
            permission: Some(format!("graphql: {}", path.join("."))),
        };
    }
    // `Could not resolve to a Repository`: the same answer as a REST 404.
    if errors
        .iter()
        .any(|e| e.kind.as_deref() == Some("NOT_FOUND"))
    {
        return ObserveError::NotFound;
    }
    if errors
        .iter()
        .any(|e| e.kind.as_deref() == Some("RATE_LIMITED"))
    {
        return ObserveError::RateLimited {
            until: now + DEFAULT_BACKOFF,
        };
    }
    ObserveError::Query {
        messages: errors.iter().map(|e| e.message.clone()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
    use time::macros::datetime;
    use time::{Duration, OffsetDateTime};

    use super::*;
    use crate::delivery::engine::ObserveError;
    use crate::delivery::github::credentials::CredentialError;

    const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);
    const P: BudgetClass = BudgetClass::Priority;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (n, v) in pairs {
            h.insert(
                HeaderName::from_bytes(n.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    struct Unavailable;

    #[async_trait::async_trait]
    impl GithubCredentials for Unavailable {
        async fn token_for(
            &self,
            _repo: &RepoRef,
            _purpose: TokenPurpose,
        ) -> Result<Option<crate::delivery::github::credentials::SecretToken>, CredentialError>
        {
            Err(CredentialError::Unavailable)
        }
    }

    #[tokio::test]
    async fn unavailable_credentials_are_transient_not_missing() {
        let t = Transport::new(
            "http://127.0.0.1:1".into(),
            Arc::new(Unavailable),
            Arc::new(crate::clock::TestClock::new(T0)),
            1,
            None,
        );
        let repo = RepoRef {
            owner: "a".into(),
            name: "b".into(),
        };
        let err = t
            .rest_get::<serde_json::Value>(&repo, "/x")
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ObserveError::Transient("credentials unavailable".into())
        );
    }

    /// A request whose connection drops after it was sent is charged: the share it may have
    /// spent is not freed for the next one.
    #[tokio::test]
    async fn a_dropped_request_is_charged() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let reset = (T0 + Duration::hours(1)).unix_timestamp();
        tokio::spawn(async move {
            let mut first = true;
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                if first {
                    first = false;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         x-ratelimit-remaining: 5\r\nx-ratelimit-reset: {reset}\r\n\
                         connection: close\r\ncontent-length: 2\r\n\r\n[]"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
                // Later requests: closed without an answer.
            }
        });
        let t = Transport::new(
            url,
            Arc::new(crate::delivery::github::credentials::StaticToken(Some(
                crate::delivery::github::credentials::SecretToken::new("t".into()),
            ))),
            Arc::new(crate::clock::TestClock::new(T0)),
            4,
            Some(20),
        );
        let repo = RepoRef {
            owner: "a".into(),
            name: "b".into(),
        };
        // The answer opens the window at remaining 5: a share of 1, none of it spent yet.
        t.rest_get::<serde_json::Value>(&repo, "/x").await.unwrap();
        let dropped = t.rest_get::<serde_json::Value>(&repo, "/x").await;
        assert!(
            matches!(dropped, Err(ObserveError::Transient(_))),
            "{dropped:?}"
        );
        let capped = t.rest_get::<serde_json::Value>(&repo, "/x").await;
        assert!(
            matches!(capped, Err(ObserveError::BudgetCapped { .. })),
            "{capped:?}"
        );
    }

    /// A server that answers every request `200 []` with `remaining` left in one window.
    async fn steady_server(remaining: u32) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let reset = (T0 + Duration::hours(1)).unix_timestamp();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     x-ratelimit-remaining: {remaining}\r\nx-ratelimit-reset: {reset}\r\n\
                     connection: close\r\ncontent-length: 2\r\n\r\n[]"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        url
    }

    fn token_transport(url: String, percent: Option<u8>) -> Transport {
        Transport::new(
            url,
            Arc::new(crate::delivery::github::credentials::StaticToken(Some(
                crate::delivery::github::credentials::SecretToken::new("t".into()),
            ))),
            Arc::new(crate::clock::TestClock::new(T0)),
            4,
            percent,
        )
    }

    /// The share follows `set_percents` from the next request, mid-window: raising it lets
    /// a capped credential go on, lowering it caps one that had room, and what was spent
    /// stays counted.
    #[tokio::test]
    async fn a_new_percent_applies_at_the_next_reserve() {
        use crate::delivery::engine::budget::BudgetPercents;
        let t = token_transport(steady_server(10).await, Some(20));
        let repo = RepoRef {
            owner: "a".into(),
            name: "b".into(),
        };
        let get = || t.rest_get::<serde_json::Value>(&repo, "/x");
        // The first answer opens the window (10 left, spent from there on); 20 % of 10 is
        // 2 more requests.
        get().await.unwrap();
        get().await.unwrap();
        get().await.unwrap();
        assert!(matches!(
            get().await,
            Err(ObserveError::BudgetCapped { .. })
        ));
        t.set_percents(BudgetPercents::uniform(50));
        for _ in 0..3 {
            get().await.unwrap();
        }
        assert!(
            matches!(get().await, Err(ObserveError::BudgetCapped { .. })),
            "5 of 10 spent"
        );
        let rest = |b: &crate::delivery::engine::status::CredentialBudget| {
            b.shares.iter().find(|s| s.api == "rest").unwrap().clone()
        };
        let b = &t.budgets()[0];
        assert_eq!((rest(b).percent, rest(b).share), (50, Some(5)));
        assert_eq!(b.setting.as_ref().map(|s| s.percent), Some(50));
        t.set_percents(BudgetPercents::uniform(30));
        assert_eq!(rest(&t.budgets()[0]).share, Some(3), "the view follows");
        assert!(matches!(
            get().await,
            Err(ObserveError::BudgetCapped { .. })
        ));
    }

    /// Reconcile work stops at 75 % of the share; a webhook item goes on to 100 %. Each
    /// read is recorded as the item's read path, and its spend counted by class.
    #[tokio::test]
    async fn reconcile_stops_at_the_reserve_and_a_webhook_goes_on() {
        use crate::store::{ReadPath, WorkOrigin};
        // 20 % of 100 is a share of 20; background work stops at 15.
        let t = token_transport(steady_server(100).await, Some(20));
        let repo = RepoRef {
            owner: "a".into(),
            name: "b".into(),
        };
        let get = || t.rest_get::<serde_json::Value>(&repo, "/x");
        let drain = |origin| async move {
            let mut ok = 0;
            loop {
                let (r, src) = source::run(origin, None, get()).await;
                match r {
                    Ok(_) => {
                        assert_eq!(src.reads, vec![ReadPath::Rest]);
                        ok += 1;
                    }
                    Err(ObserveError::BudgetCapped { .. }) => {
                        assert!(src.reads.is_empty(), "a capped read is not recorded");
                        return ok;
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
        };
        // The first answer opens the window (100 left, spent from there on).
        assert_eq!(drain(WorkOrigin::Reconcile).await, 16);
        assert_eq!(drain(WorkOrigin::Webhook).await, 5);
        let rest = t.budgets()[0]
            .shares
            .iter()
            .find(|s| s.api == "rest")
            .unwrap()
            .clone();
        assert_eq!((rest.spent, rest.spent_background), (20, 15));
        assert_eq!(
            (rest.background_cap(), rest.reserve_left()),
            (Some(15), Some(0))
        );
    }

    /// A read refreshes an answer's place: the least recently used one goes first, and
    /// one bigger than the whole cap is not kept.
    #[test]
    fn the_etag_cache_evicts_least_recently_used() {
        let entry = |etag: &str| Cached {
            etag: HeaderValue::from_str(etag).unwrap(),
            body: Bytes::from(vec![b'x'; 40]),
            link: None,
        };
        let key = |u: &str| ("static".to_string(), u.to_string());
        // Each entry is 6 + 2 + 3 + 40 = 51 bytes; two fit in 110, three do not.
        let mut c = EtagCache::new(110);
        c.put(key("/a"), entry("\"a\""));
        c.put(key("/b"), entry("\"b\""));
        assert!(c.get(&key("/a")).is_some());
        c.put(key("/c"), entry("\"c\""));
        assert!(c.get(&key("/b")).is_none(), "the least recently used goes");
        assert!(c.get(&key("/a")).is_some() && c.get(&key("/c")).is_some());
        assert_eq!(c.bytes, 102);
        c.put(key("/a"), entry("\"a2\""));
        assert_eq!(c.bytes, 103, "a replaced answer is counted once");
        c.put(
            key("/big"),
            Cached {
                body: Bytes::from(vec![b'x'; 200]),
                ..entry("\"z\"")
            },
        );
        assert!(c.get(&key("/big")).is_none());
        assert_eq!(
            c.bytes, 103,
            "nothing evicted for an answer that cannot fit"
        );
    }

    #[test]
    fn background_reads_stop_at_the_reserve() {
        let reset = T0 + Duration::hours(1);
        let mut b = ShareBudget::new(20);
        b.observe(1000, reset);
        b.spend(149, BudgetClass::Background);
        assert!(b.allows(T0, BudgetClass::Background).is_ok());
        b.spend(1, BudgetClass::Background);
        assert_eq!(b.allows(T0, BudgetClass::Background), Err(reset));
        assert!(
            b.allows(T0, P).is_ok(),
            "the reserve is left for priority work"
        );
        let v = b.view("rest");
        assert_eq!((v.spent_background, v.reserve_left()), (150, Some(50)));
        b.spend(50, P);
        assert_eq!(b.allows(T0, P), Err(reset));
        // A raised percent raises both; a new window clears the class count.
        b.set_percent(40);
        assert!(b.allows(T0, BudgetClass::Background).is_ok());
        b.observe(1000, reset + Duration::hours(1));
        assert_eq!(b.view("rest").spent_background, 0);
    }

    /// Uncapped (no percent): no share and no setting in the view.
    #[tokio::test]
    async fn an_uncapped_transport_reports_no_setting() {
        let t = token_transport(steady_server(10).await, None);
        let repo = RepoRef {
            owner: "a".into(),
            name: "b".into(),
        };
        for _ in 0..5 {
            t.rest_get::<serde_json::Value>(&repo, "/x").await.unwrap();
        }
        let b = &t.budgets()[0];
        assert!(b.shares.is_empty());
        assert_eq!(b.setting, None);
    }

    #[test]
    fn share_follows_the_percent() {
        let reset = T0 + Duration::hours(1);
        let mut b = ShareBudget::new(20);
        b.observe(1000, reset);
        b.spend(200, P);
        assert_eq!(b.allows(T0, P), Err(reset));
        b.set_percent(60);
        assert_eq!(b.view("rest").share, Some(600));
        assert!(b.allows(T0, P).is_ok(), "the same window, a larger share");
        b.spend(400, P);
        assert_eq!(b.allows(T0, P), Err(reset));
        b.set_percent(0);
        assert_eq!(b.view("rest").percent, 1, "clamped to 1");
        b.set_percent(250);
        assert_eq!(b.view("rest").percent, 100, "clamped to 100");
        b.set_percent(10);
        // A new window starts at the new percent.
        b.observe(500, reset + Duration::hours(1));
        b.spend(49, P);
        assert!(b.allows(T0, P).is_ok());
        b.spend(1, P);
        assert_eq!(b.allows(T0, P), Err(reset + Duration::hours(1)));
    }

    #[test]
    fn classify_permission_403() {
        let h = headers(&[("x-accepted-github-permissions", "pull_requests=read")]);
        assert_eq!(
            classify(403, &h, b"{}", T0),
            ObserveError::MissingPermission {
                credential: String::new(),
                permission: Some("pull_requests=read".into())
            }
        );
        assert_eq!(
            classify(403, &HeaderMap::new(), b"{}", T0),
            ObserveError::MissingPermission {
                credential: String::new(),
                permission: None,
            }
        );
    }

    #[test]
    fn classify_secondary_403() {
        let h = headers(&[("retry-after", "30")]);
        assert_eq!(
            classify(403, &h, b"{}", T0),
            ObserveError::SecondaryLimit {
                until: T0 + Duration::seconds(30)
            }
        );
        let body = br#"{"message":"You have exceeded a secondary rate limit"}"#;
        assert_eq!(
            classify(403, &HeaderMap::new(), body, T0),
            ObserveError::SecondaryLimit {
                until: T0 + Duration::seconds(60)
            }
        );
    }

    #[test]
    fn classify_exhausted_and_401() {
        let reset = T0 + Duration::minutes(10);
        let h = headers(&[
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset", &reset.unix_timestamp().to_string()),
        ]);
        assert_eq!(
            classify(403, &h, b"{}", T0),
            ObserveError::RateLimited { until: reset }
        );
        assert_eq!(
            classify(401, &HeaderMap::new(), b"{}", T0),
            ObserveError::InvalidCredential {
                credential: String::new(),
            }
        );
        assert!(matches!(
            classify(502, &HeaderMap::new(), b"", T0),
            ObserveError::Transient(_)
        ));
        assert_eq!(
            classify(404, &HeaderMap::new(), b"", T0),
            ObserveError::NotFound
        );
    }

    #[test]
    fn share_view_reports_spent_reserved_and_share() {
        let mut b = ShareBudget::new(20);
        let reset = T0 + Duration::minutes(30);
        b.observe(1000, reset);
        b.spend(5, P);
        b.reserve(T0, P).unwrap();
        let v = b.view("graphql");
        assert_eq!(
            (v.share, v.spent, v.reserved, v.window_reset, v.window_start),
            (Some(200), 5, 1, Some(reset), Some(1000))
        );
        assert_eq!((v.api, v.percent), ("graphql", 20));
        assert_eq!(ShareBudget::new(20).view("rest").share, None);
    }

    #[test]
    fn share_budget_caps_at_percent() {
        let reset = T0 + Duration::hours(1);
        let mut b = ShareBudget::new(20);
        assert!(b.allows(T0, P).is_ok(), "nothing known yet");
        b.observe(1000, reset);
        b.spend(199, P);
        assert!(b.allows(T0, P).is_ok());
        b.spend(1, P);
        assert_eq!(b.allows(T0, P), Err(reset));
        assert!(b.allows(reset + Duration::seconds(1), P).is_ok());
        let reset2 = reset + Duration::hours(1);
        b.observe(500, reset2);
        b.spend(99, P);
        assert!(b.allows(T0, P).is_ok());
        b.spend(1, P);
        assert_eq!(b.allows(T0, P), Err(reset2));
    }

    #[test]
    fn reservations_count_against_the_share() {
        let reset = T0 + Duration::hours(1);
        let mut b = ShareBudget::new(20);
        b.observe(1000, reset);
        b.spend(198, P);
        assert!(b.reserve(T0, P).is_ok());
        assert!(b.reserve(T0, P).is_ok());
        assert_eq!(
            b.reserve(T0, P),
            Err(reset),
            "two in flight hold the last two"
        );
        b.release();
        assert!(b.allows(T0, P).is_ok(), "a released unit is free again");
        b.spend(1, P);
        assert_eq!(b.allows(T0, P), Err(reset));
        b.observe(500, reset + Duration::hours(1));
        b.release();
        assert!(b.allows(T0, P).is_ok());
    }

    #[test]
    fn same_window_observe_keeps_the_start() {
        let reset = T0 + Duration::hours(1);
        let mut b = ShareBudget::new(20);
        b.observe(1000, reset);
        b.spend(150, P);
        b.observe(850, reset);
        b.spend(50, P);
        assert_eq!(b.allows(T0, P), Err(reset));
    }

    #[test]
    fn graphql_errors_classify() {
        let err = |kind: Option<&str>, path: &[&str]| GqlError {
            message: "m".into(),
            kind: kind.map(str::to_string),
            path: path.iter().map(|p| serde_json::json!(p)).collect(),
        };
        assert_eq!(
            classify_graphql(
                &[err(Some("FORBIDDEN"), &["repository", "pullRequests"])],
                T0
            ),
            ObserveError::MissingPermission {
                credential: String::new(),
                permission: Some("graphql: repository.pullRequests".into())
            }
        );
        assert_eq!(
            classify_graphql(&[err(Some("RATE_LIMITED"), &[])], T0),
            ObserveError::RateLimited {
                until: T0 + Duration::seconds(60)
            }
        );
        assert_eq!(
            classify_graphql(
                &[err(Some("NOT_FOUND"), &["repository", "pullRequest"])],
                T0
            ),
            ObserveError::NotFound
        );
        assert_eq!(
            classify_graphql(&[err(None, &[])], T0),
            ObserveError::Query {
                messages: vec!["m".into()]
            }
        );
    }
}
