//! Checking what a GitHub token may do on a repository, before it is stored, and reading a
//! credential's rate limit, for `axl github token` and `axl github status`.
//!
//! Reads are probed with one small `GET` per permission. A merge token is also probed with
//! writes to PR #0, which never exists: a 403 names the permission it lacks, but a 404 or
//! 422 does not prove the permission (GitHub may answer 404 for a resource the token cannot
//! touch), so those permissions are reported as unverified, never as granted. Nothing is
//! ever written. A 403 names its permission from `x-accepted-github-permissions`, else the
//! permission the probe stands for.

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue, USER_AGENT};
use time::OffsetDateTime;

use super::client::{REQUEST_TIMEOUT, rate_limit};
use super::credentials::{CredentialError, SecretToken, TokenPurpose};
use super::permissions::describe;
use crate::shared::github_capability::{Capability, CredentialKind, needed};

const REST_API_VERSION: &str = "2022-11-28";

pub use crate::shared::forge::{RateLimit, RepoCheck};

/// The browser address of a GitHub API: `https://api.github.com` → `https://github.com`,
/// `https://ghe.acme.io/api/v3` → `https://ghe.acme.io`; any other host keeps its scheme,
/// host and port.
pub fn web_url(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    let Ok(url) = reqwest::Url::parse(base) else {
        return base.to_string();
    };
    let host = url.host_str().unwrap_or_default();
    if host == "api.github.com" {
        return "https://github.com".to_string();
    }
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

/// `owner/name` as URL path segments, each percent-encoded, so a name with a reserved
/// character (`#`, `?`, a space) names that repository and nothing else.
fn repo_path(repo: &str) -> String {
    repo.splitn(2, '/')
        .map(|seg| url::form_urlencoded::byte_serialize(seg.as_bytes()).collect::<String>())
        .map(|seg| seg.replace('+', "%20"))
        .collect::<Vec<_>>()
        .join("/")
}

/// A method, path and the permission the probe stands for.
struct Probe {
    method: reqwest::Method,
    path: String,
    permission: String,
}

enum Outcome {
    Allowed,
    Refused(String),
    NotFound,
    Failed(String),
}

/// The probe that stands for `cap` on `repo`, or `None` when none is per repository (or
/// `GET /repos` itself, for Metadata). Writes go to PR #0 and issue #0, which never exist.
fn probe_for(cap: Capability, repo: &str, default_branch: &str) -> Option<Probe> {
    use reqwest::Method;
    let (method, path) = match cap {
        Capability::IssuesRead => (Method::GET, format!("/repos/{repo}/issues?per_page=1")),
        Capability::PullsRead => (Method::GET, format!("/repos/{repo}/pulls?per_page=1")),
        Capability::ContentsRead => (Method::GET, format!("/repos/{repo}/commits?per_page=1")),
        Capability::DeploymentsRead => {
            (Method::GET, format!("/repos/{repo}/deployments?per_page=1"))
        }
        Capability::StatusesRead => (
            Method::GET,
            format!("/repos/{repo}/commits/{default_branch}/status"),
        ),
        Capability::ContentsWrite => (Method::PUT, format!("/repos/{repo}/pulls/0/merge")),
        Capability::PullsWrite => (Method::PATCH, format!("/repos/{repo}/pulls/0")),
        Capability::IssuesWrite => (Method::PATCH, format!("/repos/{repo}/issues/0")),
        _ => return None,
    };
    let (name, level) = cap.pair();
    Some(Probe {
        method,
        path,
        permission: format!("{name}={level}"),
    })
}

pub struct TokenVerifier {
    http: reqwest::Client,
    api_url: String,
}

impl TokenVerifier {
    pub fn new(api_url: String) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("the HTTP client builds");
        Self {
            http,
            api_url: api_url.trim_end_matches('/').to_string(),
        }
    }

    async fn send(
        &self,
        token: &SecretToken,
        method: reqwest::Method,
        path: &str,
    ) -> Result<(u16, reqwest::header::HeaderMap, Vec<u8>), String> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
            .map_err(|_| "the token is not valid header text".to_string())?;
        auth.set_sensitive(true);
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.api_url))
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "axle")
            .header("X-GitHub-Api-Version", REST_API_VERSION)
            .header(AUTHORIZATION, auth);
        if method != reqwest::Method::GET {
            req = req.json(&serde_json::json!({}));
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                "request timed out"
            } else if e.is_connect() {
                "connection failed"
            } else {
                "request failed"
            }
            .to_string()
        })?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
        Ok((status, headers, body))
    }

    async fn probe(&self, token: &SecretToken, p: &Probe) -> Outcome {
        let sent = self.send(token, p.method.clone(), &p.path).await;
        // A rate limit says nothing about permissions: the check is incomplete.
        if let Ok((status, headers, body)) = &sent
            && let Some(e) = rate_limit(*status, headers, body, OffsetDateTime::now_utc())
        {
            return Outcome::Failed(e.to_string());
        }
        match sent {
            Err(e) => Outcome::Failed(e),
            Ok((status, headers, _)) => match status {
                // Only a 2xx, or 409 (an empty repository's commits, a merge conflict: the
                // permission check passed), counts as granted.
                200..=299 | 409 => Outcome::Allowed,
                404 | 422 => Outcome::NotFound,
                401 => Outcome::Failed("GitHub rejected the token".into()),
                403 => {
                    let named = headers
                        .get("x-accepted-github-permissions")
                        .and_then(|v| v.to_str().ok())
                        .map(describe)
                        .filter(|d| !d.is_empty());
                    Outcome::Refused(named.unwrap_or_else(|| describe(&p.permission)))
                }
                s => Outcome::Failed(format!("HTTP {s}")),
            },
        }
    }

    /// What `token` may do on `repo` for `purpose`. Never fails: problems land in
    /// `error`, refusals in `missing`.
    pub async fn check(&self, token: &SecretToken, repo: &str, purpose: TokenPurpose) -> RepoCheck {
        let shown = repo.to_string();
        let repo = &repo_path(repo);
        let mut check = RepoCheck {
            repo: shown,
            visible: false,
            missing: Vec::new(),
            error: None,
            unverified: Vec::new(),
            checked: Vec::new(),
        };
        let sent = self
            .send(token, reqwest::Method::GET, &format!("/repos/{repo}"))
            .await;
        // Rate limited: the check is incomplete, not a missing Metadata permission.
        if let Ok((status, headers, body)) = &sent
            && let Some(e) = rate_limit(*status, headers, body, OffsetDateTime::now_utc())
        {
            check.error = Some(e.to_string());
            return check;
        }
        let default_branch = match sent {
            Err(e) => {
                check.error = Some(e);
                return check;
            }
            Ok((200..=299, _, body)) => serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["default_branch"].as_str().map(str::to_string))
                .map(|b| {
                    url::form_urlencoded::byte_serialize(b.as_bytes())
                        .collect::<String>()
                        .replace('+', "%20")
                })
                .unwrap_or_else(|| "main".to_string()),
            Ok((404, _, _)) => {
                check.error = Some("not visible to this token".into());
                return check;
            }
            Ok((401, _, _)) => {
                check.error = Some("GitHub rejected the token".into());
                return check;
            }
            Ok((403, headers, _)) => {
                check.visible = true;
                check.checked.push(Capability::MetadataRead.words());
                let named = headers
                    .get("x-accepted-github-permissions")
                    .and_then(|v| v.to_str().ok())
                    .map(describe)
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| describe("metadata=read"));
                check.missing.push(named);
                return check;
            }
            Ok((s, _, _)) => {
                check.error = Some(format!("HTTP {s}"));
                return check;
            }
        };
        check.visible = true;
        check.checked.push(Capability::MetadataRead.words());
        // The probes follow `needed`, so the check tests what status asks for. A write also
        // probes the read it includes. There is no Checks probe (a token cannot hold Checks)
        // and no Projects probe (none is per repository): those stay unconfirmed.
        let kind = CredentialKind::from_token(token.expose());
        let mut caps: Vec<Capability> = Vec::new();
        for cap in needed(purpose == TokenPurpose::Merge, kind) {
            for c in cap.read_of().into_iter().chain([cap]) {
                if !caps.contains(&c) {
                    caps.push(c);
                }
            }
        }
        let probes: Vec<Probe> = caps
            .into_iter()
            .filter_map(|cap| probe_for(cap, repo, &default_branch))
            .collect();
        for p in &probes {
            match self.probe(token, p).await {
                Outcome::Allowed => {
                    check.checked.push(describe(&p.permission));
                }
                // The repository is visible, so a read probe's 404 (or 422) likely means the
                // permission is missing; a write probe on PR #0 proves nothing either way.
                // Neither is granted.
                Outcome::NotFound => {
                    check.checked.push(describe(&p.permission));
                    let what = describe(&p.permission);
                    if !check.unverified.contains(&what) {
                        check.unverified.push(what);
                    }
                }
                Outcome::Refused(what) => {
                    let own = describe(&p.permission);
                    check.checked.push(own.clone());
                    // GitHub named another permission (or alternatives): the probed one
                    // is refused too, but not by name, so it is not confirmed.
                    if what != own && !check.unverified.contains(&own) {
                        check.unverified.push(own);
                    }
                    if !check.missing.contains(&what) {
                        check.missing.push(what);
                    }
                }
                Outcome::Failed(e) => {
                    check.error.get_or_insert(e);
                }
            }
        }
        check
    }

    /// `GET /rate_limit` with `token`: the core REST limit.
    pub async fn rate_limit(&self, token: &SecretToken) -> Result<RateLimit, CredentialError> {
        let (status, _, body) = self
            .send(token, reqwest::Method::GET, "/rate_limit")
            .await
            .map_err(CredentialError::Mint)?;
        if !(200..=299).contains(&status) {
            return Err(CredentialError::Mint(format!("HTTP {status}")));
        }
        let v: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|_| CredentialError::Mint("unreadable rate limit".into()))?;
        let core = &v["resources"]["core"];
        let reset = core["reset"].as_i64().unwrap_or_default();
        Ok(RateLimit {
            limit: core["limit"].as_u64().unwrap_or_default(),
            remaining: core["remaining"].as_u64().unwrap_or_default(),
            reset_at: OffsetDateTime::from_unix_timestamp(reset)
                .unwrap_or(OffsetDateTime::UNIX_EPOCH),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_url_from_api_url() {
        assert_eq!(web_url("https://api.github.com"), "https://github.com");
        assert_eq!(web_url("https://api.github.com/"), "https://github.com");
        assert_eq!(web_url("https://ghe.acme.io/api/v3"), "https://ghe.acme.io");
        assert_eq!(web_url("http://127.0.0.1:9000"), "http://127.0.0.1:9000");
    }

    #[test]
    fn repo_path_encodes_each_segment() {
        assert_eq!(repo_path("acme/web"), "acme/web");
        assert_eq!(repo_path("acme/we b#1"), "acme/we%20b%231");
        assert_eq!(repo_path("ac?me/x/y"), "ac%3Fme/x%2Fy");
    }
}
