//! A small client for the server endpoints `axl login` and `axl logout` use. Secrets (the
//! token, the device code) travel only in request bodies or the `Authorization` header, and
//! never appear in `Debug` output or error text.

use std::fmt;
use std::time::Duration;

use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use super::ClientError;

const TIMEOUT: Duration = Duration::from_secs(15);

pub struct Api {
    base: String,
    client: reqwest::Client,
    /// Print the version notice (`version::notice_once`) for this server's replies.
    notices: bool,
    /// Sent as `X-Axl-Scope` on every request (see [`Api::scoped`]).
    scope: Option<String>,
}

#[derive(Deserialize)]
pub struct DeviceStartReply {
    pub device_code: String,
    pub user_code: String,
    pub verify_url: String,
    pub interval: u64,
    pub expires_in: u64,
}

impl fmt::Debug for DeviceStartReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceStartReply")
            .field("device_code", &"<redacted>")
            .field("user_code", &self.user_code)
            .field("verify_url", &self.verify_url)
            .field("interval", &self.interval)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

#[derive(PartialEq, Eq)]
pub enum PollStatus {
    Pending,
    SlowDown,
    /// HTTP 429; wait this many seconds (the `Retry-After`, when the server sent one).
    RateLimited(Option<u64>),
    Denied,
    Expired,
    Token(String),
}

impl fmt::Debug for PollStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => f.write_str("Pending"),
            Self::SlowDown => f.write_str("SlowDown"),
            Self::RateLimited(s) => write!(f, "RateLimited({s:?})"),
            Self::Denied => f.write_str("Denied"),
            Self::Expired => f.write_str("Expired"),
            Self::Token(_) => f.write_str("Token(<redacted>)"),
        }
    }
}

/// `GET /v1/session`: what Axle knows about one session's turn and how to wake it.
#[derive(Deserialize, Debug)]
pub struct SessionState {
    pub wake_channel: crate::domain::WakeChannel,
    pub turn_state: crate::domain::TurnState,
}

#[derive(Deserialize, Debug)]
pub struct WhoAmI {
    pub label: String,
    pub version: String,
    /// The oldest client the server accepts; absent from servers before the handshake.
    #[serde(default)]
    pub min_client: Option<String>,
}

/// One scope from `GET /v1/scopes`.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ScopeInfo {
    pub id: String,
    pub name: String,
}

impl Api {
    pub fn new(base: &str) -> Self {
        let client = reqwest::Client::builder()
            .default_headers(crate::version::client_headers())
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            base: base.trim_end_matches('/').to_string(),
            client,
            notices: true,
            scope: None,
        }
    }

    /// An `Api` for the selected server ([`crate::client::target_or_default`]): `url` (the
    /// server's URL, or `AXL_SERVER_URL` in its place), with the selected scope on every
    /// request.
    pub fn for_target(dir: &crate::client::AxlDir, url: &str) -> Self {
        let (target, _) = crate::client::target_or_default(dir, None);
        Self::new(url).scoped(target.scope.as_deref())
    }

    /// Names `scope` in `X-Axl-Scope` on every request (`None`: no header).
    pub fn scoped(mut self, scope: Option<&str>) -> Self {
        self.scope = scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        self
    }

    /// No version notice: for `axl status`, which reports the versions in its own lines.
    pub fn quiet(mut self) -> Self {
        self.notices = false;
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, ClientError> {
        let req = match &self.scope {
            Some(s) => req.header(crate::shared::protocol::SCOPE_HEADER, s),
            None => req,
        };
        let res = req.send().await.map_err(|e| {
            // Without the URL: reqwest errors embed it, and this keeps one stable message.
            let why = if e.is_timeout() {
                "timed out"
            } else if e.is_connect() {
                "connection failed"
            } else {
                "request failed"
            };
            ClientError::Http(format!("{why} talking to {}", self.base))
        })?;
        if res.status().is_redirection() {
            // Redirects are off (a token must not follow one), so say where it points.
            let to = res
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("another address");
            // A scheme or host move keeps the path; the user wants the base URL.
            let path = res.url().path();
            let to = to.strip_suffix(path).unwrap_or(to);
            return Err(ClientError::Http(format!(
                "{} redirects to {to}; use that URL instead",
                self.base
            )));
        }
        if self.notices {
            crate::version::notice_once(&self.base, res.headers());
        }
        if res.status() == StatusCode::UPGRADE_REQUIRED {
            let body = body_json(res).await;
            let min = body
                .get("min_client")
                .and_then(Value::as_str)
                .unwrap_or("a newer version");
            return Err(ClientError::TooOld(crate::version::too_old_text(
                crate::version::VERSION,
                &self.base,
                min,
            )));
        }
        Ok(res)
    }

    /// `GET /readyz` asking for JSON: what the server says of itself when it is ready. An
    /// older server answers plain `ok`, which reads as a `Readiness` with nothing known.
    pub async fn readiness(&self) -> Result<Readiness, ClientError> {
        let res = self
            .send(
                self.client
                    .get(self.url("/readyz"))
                    .header(reqwest::header::ACCEPT, "application/json"),
            )
            .await?;
        if !res.status().is_success() {
            return Err(ClientError::Http(format!(
                "{} is not ready (HTTP {})",
                self.base,
                res.status().as_u16()
            )));
        }
        Ok(serde_json::from_value(body_json(res).await).unwrap_or_default())
    }

    pub async fn readyz(&self) -> Result<(), ClientError> {
        let res = self.send(self.client.get(self.url("/readyz"))).await?;
        if res.status().is_success() {
            Ok(())
        } else {
            Err(ClientError::Http(format!(
                "{} is not ready (HTTP {})",
                self.base,
                res.status().as_u16()
            )))
        }
    }

    /// Redeems a one-time code; the token. `current` is this machine's existing token, if
    /// any, so its own use of `host` does not count as a clash.
    pub async fn enroll(
        &self,
        code: &str,
        host: &str,
        current: Option<&str>,
    ) -> Result<String, ClientError> {
        let mut req = self
            .client
            .post(self.url("/v1/enroll"))
            .json(&json!({ "code": code, "host": host }));
        if let Some(t) = current {
            req = req.bearer_auth(t);
        }
        let res = self.send(req).await?;
        let body = host_checked(res).await?;
        token_of(&body)
    }

    pub async fn login_start(
        &self,
        host: &str,
        current: Option<&str>,
    ) -> Result<DeviceStartReply, ClientError> {
        let mut req = self
            .client
            .post(self.url("/v1/login/start"))
            .json(&json!({ "host": host }));
        if let Some(t) = current {
            req = req.bearer_auth(t);
        }
        let res = self.send(req).await?;
        let body = host_checked(res).await?;
        serde_json::from_value(body)
            .map_err(|_| ClientError::Server("malformed login/start reply".into()))
    }

    /// One device-login poll. `current` is this machine's existing token, if any: the
    /// server then records the new token as its replacement (the same machine).
    pub async fn login_poll(
        &self,
        device_code: &str,
        current: Option<&str>,
    ) -> Result<PollStatus, ClientError> {
        let mut req = self
            .client
            .post(self.url("/v1/login/poll"))
            .json(&json!({ "device_code": device_code }));
        if let Some(t) = current {
            req = req.bearer_auth(t);
        }
        let res = self.send(req).await?;
        let status = res.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let wait = res
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse().ok());
            return Ok(PollStatus::RateLimited(wait));
        }
        let body = body_json(res).await;
        if status.is_success() {
            return Ok(PollStatus::Token(token_of(&body)?));
        }
        match error_text(&body, status).as_str() {
            "authorization_pending" => Ok(PollStatus::Pending),
            "slow_down" => Ok(PollStatus::SlowDown),
            "denied" => Ok(PollStatus::Denied),
            "expired" => Ok(PollStatus::Expired),
            other => Err(ClientError::Server(other.to_string())),
        }
    }

    pub async fn whoami(&self, token: &str) -> Result<WhoAmI, ClientError> {
        let res = self
            .send(self.client.get(self.url("/v1/whoami")).bearer_auth(token))
            .await?;
        let body = ok_body(res).await?;
        serde_json::from_value(body)
            .map_err(|_| ClientError::Server("malformed whoami reply".into()))
    }

    /// Effective settings for the selected scope or project.
    pub async fn settings(&self, token: &str, project: Option<&str>) -> Result<Value, ClientError> {
        let mut url = self.url("/v1/settings");
        if let Some(project) = project {
            url = url::form_urlencoded::Serializer::new(format!("{url}?"))
                .append_pair("project", project)
                .finish();
        }
        let res = self.send(self.client.get(url).bearer_auth(token)).await?;
        ok_body(res).await
    }

    /// Validate a local config file with the server's registered key metadata.
    pub async fn config_validate(
        &self,
        token: &str,
        file: &str,
        text: &str,
        project: Option<&str>,
    ) -> Result<Value, ClientError> {
        let res = self
            .send(
                self.client
                    .post(self.url("/v1/config/validate"))
                    .bearer_auth(token)
                    .json(&json!({ "file": file, "text": text, "project": project })),
            )
            .await?;
        ok_body(res).await
    }

    /// One of this token's sessions: its wake channel and turn state. The session goes in
    /// the `X-Axl-Session` header, never in the URL; a server from before the header says
    /// so ([`crate::bridge::receiver::SERVER_LACKS_SESSION_HEADER`]).
    pub async fn session_state(
        &self,
        token: &str,
        session: crate::domain::SessionId,
    ) -> Result<SessionState, ClientError> {
        let res = self
            .send(
                self.client
                    .get(self.url("/v1/session"))
                    .header(crate::shared::protocol::SESSION_HEADER, session.to_string())
                    .bearer_auth(token),
            )
            .await?;
        if res.status() == StatusCode::BAD_REQUEST {
            let body = res.text().await.unwrap_or_default();
            return Err(ClientError::Server(
                if crate::bridge::receiver::is_old_server_rejection(&body) {
                    crate::bridge::receiver::SERVER_LACKS_SESSION_HEADER.to_string()
                } else {
                    let json = serde_json::from_str(&body).unwrap_or(Value::Null);
                    error_text(&json, StatusCode::BAD_REQUEST)
                },
            ));
        }
        let body = ok_body(res).await?;
        serde_json::from_value(body)
            .map_err(|_| ClientError::Server("malformed session reply".into()))
    }

    /// `GET /v1/scopes`: the scopes this token is granted. A server from before scopes
    /// (404) has one, `default`.
    pub async fn scopes(&self, token: &str) -> Result<Vec<ScopeInfo>, ClientError> {
        let res = self
            .send(self.client.get(self.url("/v1/scopes")).bearer_auth(token))
            .await?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(vec![ScopeInfo {
                id: crate::shared::protocol::DEFAULT_SCOPE.to_string(),
                name: crate::shared::protocol::DEFAULT_SCOPE.to_string(),
            }]);
        }
        let body = ok_body(res).await?;
        serde_json::from_value(body.get("scopes").cloned().unwrap_or(Value::Null))
            .map_err(|_| ClientError::Server("malformed scopes reply".into()))
    }

    /// `POST /v1/review-jobs/claim`: the oldest review job this token may run (asking for
    /// `reviewer` when given, none of `skip`, only ones after `after`), leased to it, or
    /// `None` when there is none.
    pub async fn review_job_claim(
        &self,
        token: &str,
        reviewer: Option<&str>,
        skip: &[uuid::Uuid],
        after: Option<uuid::Uuid>,
    ) -> Result<Option<ReviewJob>, ClientError> {
        let res = self
            .send(
                self.client
                    .post(self.url("/v1/review-jobs/claim"))
                    .bearer_auth(token)
                    .json(&{
                        // `after` only when set: an older server's body has no such field.
                        let mut body = json!({"reviewer": reviewer, "skip": skip});
                        if let Some(after) = after {
                            body["after"] = json!(after);
                        }
                        body
                    }),
            )
            .await?;
        let body = ok_body(res).await?;
        serde_json::from_value(body.get("job").cloned().unwrap_or(Value::Null))
            .map_err(|_| ClientError::Server("malformed review job reply".into()))
    }

    /// `POST /v1/review-jobs/{id}/release`: returns a held job to the queue at once; `false`
    /// when the lease is already lost (409).
    pub async fn review_job_release(
        &self,
        token: &str,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
    ) -> Result<bool, ClientError> {
        let res = self
            .send(
                self.client
                    .post(self.url(&format!("/v1/review-jobs/{id}/release")))
                    .bearer_auth(token)
                    .json(&json!({"lease_token": lease_token})),
            )
            .await?;
        if res.status() == StatusCode::CONFLICT {
            return Ok(false);
        }
        ok_body(res).await.map(|_| true)
    }

    /// `POST /v1/review-jobs/{id}/renew`: `false` when the lease is lost (409).
    pub async fn review_job_renew(
        &self,
        token: &str,
        id: uuid::Uuid,
        lease_token: uuid::Uuid,
    ) -> Result<bool, ClientError> {
        let res = self
            .send(
                self.client
                    .post(self.url(&format!("/v1/review-jobs/{id}/renew")))
                    .bearer_auth(token)
                    .json(&json!({ "lease_token": lease_token })),
            )
            .await?;
        if res.status() == StatusCode::CONFLICT {
            return Ok(false);
        }
        ok_body(res).await.map(|_| true)
    }

    /// `POST /v1/review-jobs/{id}/receipt` with `receipt` (its `lease_token`, reviewer,
    /// host and findings); the server's outcome.
    pub async fn review_job_receipt(
        &self,
        token: &str,
        id: uuid::Uuid,
        receipt: &Value,
    ) -> Result<Value, ClientError> {
        let res = self
            .send(
                self.client
                    .post(self.url(&format!("/v1/review-jobs/{id}/receipt")))
                    .bearer_auth(token)
                    .json(receipt),
            )
            .await?;
        ok_body(res).await
    }

    /// Revokes the calling token on the server.
    pub async fn revoke_self(&self, token: &str) -> Result<(), ClientError> {
        let res = self
            .send(
                self.client
                    .post(self.url("/v1/token/revoke"))
                    .bearer_auth(token)
                    .json(&json!({})),
            )
            .await?;
        ok_body(res).await.map(|_| ())
    }
}

/// A review job `POST /v1/review-jobs/claim` leased to this token.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ReviewJob {
    pub id: uuid::Uuid,
    /// `owner/name`.
    pub repo: String,
    pub number: i64,
    pub head_sha: String,
    pub base_sha: String,
    #[serde(default)]
    pub base_ref: String,
    /// `codex` or `claude`.
    pub reviewer: String,
    pub lease_token: uuid::Uuid,
}

/// The JSON `/readyz` body (`http::readiness_json`). Every field is optional: an older
/// server sends none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Readiness {
    /// `web`, `worker` or `all`.
    #[serde(default)]
    pub role: Option<String>,
    /// Whether the process holds the leader lease; absent on a `web` process.
    #[serde(default)]
    pub leader: Option<bool>,
    #[serde(default)]
    pub version: Option<String>,
    /// `ok`, `unavailable` or (a worker a supervised web process cannot reach)
    /// `unreachable`.
    #[serde(default)]
    pub status: Option<String>,
    /// A supervised web process's worker child (`axl serve --role all`), as it answers.
    #[serde(default)]
    pub worker: Option<Box<Readiness>>,
}

async fn body_json(res: reqwest::Response) -> Value {
    res.json().await.unwrap_or(Value::Null)
}

/// As `ok_body`, but a refused machine name (`host_taken`, `invalid_host`) is
/// `ClientError::HostTaken` with the server's explanation.
async fn host_checked(res: reqwest::Response) -> Result<Value, ClientError> {
    let status = res.status();
    let body = body_json(res).await;
    if status.is_success() {
        return Ok(body);
    }
    let error = error_text(&body, status);
    if error == "host_taken" || error == "invalid_host" {
        let detail = body
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("the server refused this machine name");
        return Err(ClientError::HostTaken(detail.to_string()));
    }
    Err(ClientError::Server(error))
}

/// The JSON body of a success reply; the server's `error` text otherwise.
async fn ok_body(res: reqwest::Response) -> Result<Value, ClientError> {
    let status = res.status();
    let body = body_json(res).await;
    if status.is_success() {
        Ok(body)
    } else {
        Err(ClientError::Server(error_text(&body, status)))
    }
}

fn error_text(body: &Value, status: StatusCode) -> String {
    body.get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()))
}

fn token_of(body: &Value) -> Result<String, ClientError> {
    body.get("token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ClientError::Server("reply carried no token".into()))
}
