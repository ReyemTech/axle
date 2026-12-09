//! The GitHub transport: one credential's requests, bounded in flight, classified into
//! `ObserveError`s, backed off after a limit and held to the engine's share of the rate
//! budget. No token text leaves this module: errors carry status codes and header values
//! GitHub sent, never the `Authorization` header.

use std::sync::{Arc, Mutex};

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use time::{Duration, OffsetDateTime};
use tokio::sync::Semaphore;

use crate::clock::Clock;
use crate::delivery::engine::ObserveError;
use crate::delivery::github::client::{REQUEST_TIMEOUT, graphql_url, next_page};
use crate::delivery::github::credentials::{GithubCredentials, TokenPurpose};
use crate::delivery::links::RepoRef;

/// How long a secondary limit without a `Retry-After`, or a GraphQL `RATE_LIMITED`, waits.
const DEFAULT_BACKOFF: Duration = Duration::seconds(60);
const REST_API_VERSION: &str = "2022-11-28";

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
#[derive(Debug, Clone)]
pub struct ShareBudget {
    percent: u8,
    reset: Option<OffsetDateTime>,
    start_remaining: Option<u32>,
    spent: u32,
}

impl ShareBudget {
    pub fn new(percent: u8) -> Self {
        Self {
            percent,
            reset: None,
            start_remaining: None,
            spent: 0,
        }
    }

    /// A new reset time starts a new window.
    pub fn observe(&mut self, remaining: u32, reset: OffsetDateTime) {
        if self.reset != Some(reset) {
            self.reset = Some(reset);
            self.start_remaining = Some(remaining);
            self.spent = 0;
        }
    }

    pub fn spend(&mut self, cost: u32) {
        self.spent = self.spent.saturating_add(cost);
    }

    /// `Ok` while the share is not used up, nothing is known yet, or the window's reset has
    /// passed; `Err(reset)` otherwise.
    pub fn allows(&self, now: OffsetDateTime) -> Result<(), OffsetDateTime> {
        let (Some(start), Some(reset)) = (self.start_remaining, self.reset) else {
            return Ok(());
        };
        if now >= reset {
            return Ok(());
        }
        let share = u64::from(start) * u64::from(self.percent) / 100;
        if u64::from(self.spent) < share {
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
}

#[derive(Clone, Copy)]
enum Api {
    Graphql,
    Rest,
}

pub struct Transport {
    http: reqwest::Client,
    api_url: String,
    creds: Arc<dyn GithubCredentials>,
    permits: Semaphore,
    state: Mutex<CredState>,
    clock: Arc<dyn Clock>,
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
            permits: Semaphore::new(concurrency.max(1)),
            state: Mutex::new(CredState {
                backoff: None,
                graphql: budget_percent.map(ShareBudget::new),
                rest: budget_percent.map(ShareBudget::new),
            }),
            clock,
        }
    }

    /// One GraphQL POST with the read token, holding one permit.
    pub async fn graphql<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        query: &str,
        vars: serde_json::Value,
    ) -> Result<T, ObserveError> {
        let body = serde_json::json!({ "query": query, "variables": vars });
        let url = graphql_url(&self.api_url);
        let (_, bytes) = self
            .send(repo, Api::Graphql, |http| http.post(&url).json(&body))
            .await?;
        let envelope: GqlEnvelope<serde_json::Value> = match serde_json::from_slice(&bytes) {
            Ok(e) => e,
            Err(_) => {
                self.charge(Api::Graphql, 1);
                return Err(ObserveError::Decode);
            }
        };
        let now = self.clock.now();
        match envelope.data.as_ref().and_then(|d| d.get("rateLimit")) {
            Some(rate) => self.observe_graphql_rate(rate),
            None => self.charge(Api::Graphql, 1),
        }
        if !envelope.errors.is_empty() {
            let err = classify_graphql(&envelope.errors, now);
            self.note_limit(&err);
            return Err(err);
        }
        let data = envelope.data.ok_or(ObserveError::Decode)?;
        serde_json::from_value(data).map_err(|_| ObserveError::Decode)
    }

    /// One REST GET, holding one permit: the body and the `Link` header's next page.
    pub async fn rest_get<T: DeserializeOwned>(
        &self,
        repo: &RepoRef,
        path_and_query: &str,
    ) -> Result<(T, Option<u32>), ObserveError> {
        let url = format!("{}{}", self.api_url, path_and_query);
        let (headers, bytes) = self
            .send(repo, Api::Rest, |http| {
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

    /// The shared request path: wait for a permit, honour the backoff and the budget, send
    /// with the read token, and classify a non-2xx answer.
    async fn send(
        &self,
        repo: &RepoRef,
        api: Api,
        build: impl FnOnce(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<(HeaderMap, Vec<u8>), ObserveError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| ObserveError::Transient("transport closed".into()))?;
        self.precheck(api)?;
        let token = match self.creds.token_for(repo, TokenPurpose::Read).await {
            Ok(Some(token)) => token,
            Ok(None) => return Err(ObserveError::NoCredential),
            Err(_) => return Err(ObserveError::Transient("credentials unavailable".into())),
        };
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
            .map_err(|_| ObserveError::InvalidCredential)?;
        auth.set_sensitive(true);
        drop(token);
        let req = build(&self.http)
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header(AUTHORIZATION, auth);
        let resp = req.send().await.map_err(|e| {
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
        let headers = resp.headers().clone();
        // GitHub charges quota for every answer, failed or not.
        if matches!(api, Api::Rest) {
            self.observe_rest_rate(&headers);
        } else if !status.is_success() {
            self.charge(api, 1);
            self.observe_headers(api, &headers);
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| ObserveError::Transient("response body failed".into()))?;
        if !status.is_success() {
            let err = classify(status.as_u16(), &headers, &bytes, self.clock.now());
            self.note_limit(&err);
            return Err(err);
        }
        Ok((headers, bytes.to_vec()))
    }

    /// The backoff, then the budget share: errors without sending.
    fn precheck(&self, api: Api) -> Result<(), ObserveError> {
        let now = self.clock.now();
        let st = self.state.lock().unwrap();
        if let Some(err) = &st.backoff
            && err.until().is_some_and(|u| u > now)
        {
            return Err(err.clone());
        }
        let budget = match api {
            Api::Graphql => &st.graphql,
            Api::Rest => &st.rest,
        };
        if let Some(b) = budget {
            b.allows(now)
                .map_err(|until| ObserveError::BudgetCapped { until })?;
        }
        Ok(())
    }

    /// A rate or secondary limit backs this credential off.
    fn note_limit(&self, err: &ObserveError) {
        if matches!(
            err,
            ObserveError::RateLimited { .. } | ObserveError::SecondaryLimit { .. }
        ) {
            self.state.lock().unwrap().backoff = Some(err.clone());
        }
    }

    fn observe_graphql_rate(&self, rate: &serde_json::Value) {
        let cost = rate.get("cost").and_then(|v| v.as_u64()).unwrap_or(1);
        let remaining = rate.get("remaining").and_then(|v| v.as_u64());
        let reset = rate.get("resetAt").and_then(|v| v.as_str()).and_then(|s| {
            OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
        });
        let mut st = self.state.lock().unwrap();
        if let Some(b) = st.graphql.as_mut() {
            b.spend(u32::try_from(cost).unwrap_or(u32::MAX));
            if let (Some(remaining), Some(reset)) = (remaining, reset) {
                b.observe(u32::try_from(remaining).unwrap_or(u32::MAX), reset);
            }
        }
    }

    fn budget_mut(st: &mut CredState, api: Api) -> Option<&mut ShareBudget> {
        match api {
            Api::Graphql => st.graphql.as_mut(),
            Api::Rest => st.rest.as_mut(),
        }
    }

    /// Spends `cost` of the share for `api`.
    fn charge(&self, api: Api, cost: u32) {
        if let Some(b) = Self::budget_mut(&mut self.state.lock().unwrap(), api) {
            b.spend(cost);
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
        if let Some(b) = Self::budget_mut(&mut self.state.lock().unwrap(), api) {
            b.observe(u32::try_from(remaining).unwrap_or(u32::MAX), reset);
        }
    }

    /// A REST answer costs one request; its headers say where the window stands.
    fn observe_rest_rate(&self, headers: &HeaderMap) {
        self.charge(Api::Rest, 1);
        self.observe_headers(Api::Rest, headers);
    }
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
        401 => ObserveError::InvalidCredential,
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

/// A `FORBIDDEN` error is a missing permission (naming the field path), `RATE_LIMITED` a
/// primary limit; anything else is a rejected query.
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
            permission: Some(format!("graphql: {}", path.join("."))),
        };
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

    #[test]
    fn classify_permission_403() {
        let h = headers(&[("x-accepted-github-permissions", "pull_requests=read")]);
        assert_eq!(
            classify(403, &h, b"{}", T0),
            ObserveError::MissingPermission {
                permission: Some("pull_requests=read".into())
            }
        );
        assert_eq!(
            classify(403, &HeaderMap::new(), b"{}", T0),
            ObserveError::MissingPermission { permission: None }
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
            ObserveError::InvalidCredential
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
    fn share_budget_caps_at_percent() {
        let reset = T0 + Duration::hours(1);
        let mut b = ShareBudget::new(20);
        assert!(b.allows(T0).is_ok(), "nothing known yet");
        b.observe(1000, reset);
        b.spend(199);
        assert!(b.allows(T0).is_ok());
        b.spend(1);
        assert_eq!(b.allows(T0), Err(reset));
        assert!(b.allows(reset + Duration::seconds(1)).is_ok());
        let reset2 = reset + Duration::hours(1);
        b.observe(500, reset2);
        b.spend(99);
        assert!(b.allows(T0).is_ok());
        b.spend(1);
        assert_eq!(b.allows(T0), Err(reset2));
    }

    #[test]
    fn same_window_observe_keeps_the_start() {
        let reset = T0 + Duration::hours(1);
        let mut b = ShareBudget::new(20);
        b.observe(1000, reset);
        b.spend(150);
        b.observe(850, reset);
        b.spend(50);
        assert_eq!(b.allows(T0), Err(reset));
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
            classify_graphql(&[err(None, &[])], T0),
            ObserveError::Query {
                messages: vec!["m".into()]
            }
        );
    }
}
