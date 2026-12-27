//! The node's calls to `/v1/enroll` and `/v1/fleet/*` (plan §4). Tokens go only in the
//! `Authorization` header; errors never carry a token or the URL's query.

use std::time::Duration;

use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::shared::fleet as wire;

const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// 409 `run_lost`: the run is no longer this claim; kill it.
    Lost,
    /// Anything else, in words.
    Failed(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lost => f.write_str("the run is no longer live (run_lost)"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// `POST /v1/enroll` with a node code.
pub struct Enrolled {
    pub token: String,
    pub node_id: Option<String>,
}

/// `git-token`'s answer.
pub enum GitTokenReply {
    Token(wire::GitToken),
    /// 409 `no_app`: use the machine's own GitHub credentials, for this reason.
    NoApp(String),
}

#[derive(Clone)]
pub struct NodeApi {
    base: String,
    client: reqwest::Client,
    /// No overall timeout: the stream stays open.
    stream_client: reqwest::Client,
}

impl NodeApi {
    pub fn new(base: &str) -> Self {
        let build = |timeout: Option<Duration>| {
            let mut b = reqwest::Client::builder()
                .default_headers(crate::version::client_headers())
                .connect_timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none());
            if let Some(t) = timeout {
                b = b.timeout(t);
            }
            b.build().unwrap_or_default()
        };
        Self {
            base: base.trim_end_matches('/').to_string(),
            client: build(Some(TIMEOUT)),
            stream_client: build(None),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, ApiError> {
        let res = req.send().await.map_err(|e| {
            let why = if e.is_timeout() {
                "timed out"
            } else if e.is_connect() {
                "connection failed"
            } else {
                "request failed"
            };
            ApiError::Failed(format!("{why} talking to {}", self.base))
        })?;
        if res.status() == StatusCode::CONFLICT {
            let body: Value = res.json().await.unwrap_or(Value::Null);
            return Err(match body["error"].as_str() {
                Some(wire::RUN_LOST) => ApiError::Lost,
                Some("no_app") => ApiError::Failed(format!(
                    "no_app: {}",
                    body["detail"].as_str().unwrap_or("no GitHub App token")
                )),
                other => ApiError::Failed(format!("refused: {}", other.unwrap_or("HTTP 409"))),
            });
        }
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let body: Value = res.json().await.unwrap_or(Value::Null);
            let why = body["error"].as_str().map_or_else(
                || format!("HTTP {status}"),
                |e| format!("{e} (HTTP {status})"),
            );
            return Err(ApiError::Failed(why));
        }
        Ok(res)
    }

    async fn json<T: DeserializeOwned>(res: reqwest::Response, what: &str) -> Result<T, ApiError> {
        res.json::<T>()
            .await
            .map_err(|_| ApiError::Failed(format!("malformed {what} reply")))
    }

    fn run_req(&self, run: Uuid, what: &str, token: &str, epoch: i64) -> reqwest::RequestBuilder {
        self.client
            .post(self.url(&format!("/v1/fleet/runs/{run}/{what}")))
            .bearer_auth(token)
            .header(wire::EPOCH_HEADER, epoch.to_string())
    }

    pub async fn enroll(&self, code: &str, host: &str) -> Result<Enrolled, ApiError> {
        let res = self
            .send(
                self.client
                    .post(self.url("/v1/enroll"))
                    .json(&json!({ "code": code, "host": host, "purpose": "node" })),
            )
            .await
            .map_err(|e| match e {
                ApiError::Failed(why) if why.contains("invalid") => ApiError::Failed(
                    "the code is invalid, expired or already used; make a new one on the \
                     Fleet page"
                        .into(),
                ),
                e => e,
            })?;
        let body: Value = Self::json(res, "enroll").await?;
        let token = body["token"]
            .as_str()
            .ok_or_else(|| ApiError::Failed("the reply carried no token".into()))?
            .to_string();
        Ok(Enrolled {
            token,
            node_id: body["node_id"].as_str().map(str::to_string),
        })
    }

    pub async fn heartbeat(
        &self,
        token: &str,
        hb: &wire::Heartbeat,
    ) -> Result<wire::HeartbeatReply, ApiError> {
        let res = self
            .send(
                self.client
                    .post(self.url("/v1/fleet/heartbeat"))
                    .bearer_auth(token)
                    .json(hb),
            )
            .await?;
        Self::json(res, "heartbeat").await
    }

    /// `None` when there is nothing to take (204).
    pub async fn claim(
        &self,
        token: &str,
        req: &wire::ClaimRequest,
    ) -> Result<Option<wire::ClaimedRun>, ApiError> {
        let res = self
            .send(
                self.client
                    .post(self.url("/v1/fleet/claim"))
                    .bearer_auth(token)
                    .json(req),
            )
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        Self::json(res, "claim").await.map(Some)
    }

    /// `GET /v1/fleet/stream`: the open response, read with `bridge::sse::SseParser`.
    pub async fn stream(&self, token: &str) -> Result<reqwest::Response, ApiError> {
        self.send(
            self.stream_client
                .get(self.url("/v1/fleet/stream"))
                .bearer_auth(token)
                .header(reqwest::header::ACCEPT, "text/event-stream"),
        )
        .await
    }

    pub async fn phase(
        &self,
        run: Uuid,
        token: &str,
        epoch: i64,
        detail: Option<&str>,
    ) -> Result<(), ApiError> {
        let body = wire::PhaseReport {
            phase: "preparing".into(),
            detail: detail.map(str::to_string),
        };
        self.send(self.run_req(run, "phase", token, epoch).json(&body))
            .await
            .map(|_| ())
    }

    pub async fn log(
        &self,
        run: Uuid,
        token: &str,
        epoch: i64,
        upload: &wire::LogUpload,
    ) -> Result<wire::LogReply, ApiError> {
        let res = self
            .send(self.run_req(run, "log", token, epoch).json(upload))
            .await?;
        Self::json(res, "log").await
    }

    pub async fn finish(
        &self,
        run: Uuid,
        token: &str,
        epoch: i64,
        report: &wire::FinishReport,
    ) -> Result<(), ApiError> {
        self.send(self.run_req(run, "finish", token, epoch).json(report))
            .await
            .map(|_| ())
    }

    pub async fn git_token(
        &self,
        run: Uuid,
        token: &str,
        epoch: i64,
    ) -> Result<GitTokenReply, ApiError> {
        match self
            .send(
                self.run_req(run, "git-token", token, epoch)
                    .json(&json!({})),
            )
            .await
        {
            Ok(res) => Self::json(res, "git-token").await.map(GitTokenReply::Token),
            Err(ApiError::Failed(why)) if why.starts_with("no_app: ") => Ok(GitTokenReply::NoApp(
                why.trim_start_matches("no_app: ").to_string(),
            )),
            Err(e) => Err(e),
        }
    }

    /// `bundle`: the run's instructions, skills and auto-installed plugins; `None` from a
    /// server older than this route (404), which the run goes on without.
    pub async fn bundle(
        &self,
        run: Uuid,
        token: &str,
        epoch: i64,
    ) -> Result<Option<wire::RunBundle>, ApiError> {
        match self
            .send(self.run_req(run, "bundle", token, epoch).json(&json!({})))
            .await
        {
            Ok(res) => Self::json(res, "bundle").await.map(Some),
            // Only a bare 404 (no route); a known run route answers with an `error` body.
            Err(ApiError::Failed(why)) if why == "HTTP 404" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Fetches the bound provider API key once for this live run. `None` means it has no
    /// API-key binding (including `local`, whose login never leaves the node).
    pub async fn run_credential(
        &self,
        run: Uuid,
        token: &str,
        epoch: i64,
    ) -> Result<Option<wire::RunCredential>, ApiError> {
        let status = self
            .send(
                self.run_req(run, "credential/status", token, epoch)
                    .json(&json!({})),
            )
            .await?;
        if status.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if !credential_transport_is_secure(&self.base) {
            return Err(ApiError::Failed(
                "provider credential delivery requires HTTPS (except on loopback)".into(),
            ));
        }
        let res = self
            .send(
                self.run_req(run, "credential", token, epoch)
                    .json(&json!({})),
            )
            .await?;
        if res.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        Self::json(res, "run credential").await.map(Some)
    }
}

pub(super) fn credential_transport_is_secure(base: &str) -> bool {
    reqwest::Url::parse(base).is_ok_and(|url| {
        if url.scheme() == "https" {
            return true;
        }
        if url.scheme() != "http" {
            return false;
        }
        match url.host_str() {
            Some("localhost") => true,
            Some(host) => host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()),
            None => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{NodeApi, credential_transport_is_secure};

    #[test]
    fn provider_credentials_require_https_off_loopback() {
        assert!(credential_transport_is_secure("https://axle.example"));
        assert!(credential_transport_is_secure("http://localhost:7420"));
        assert!(credential_transport_is_secure("http://127.0.0.1:7420"));
        assert!(!credential_transport_is_secure("http://axle.example"));
        assert!(!credential_transport_is_secure("http://192.0.2.3:7420"));
    }

    #[tokio::test]
    async fn no_binding_over_http_returns_without_secret_request() {
        use axum::Router;
        use axum::http::StatusCode;
        use axum::routing::post;

        let app = Router::new().route(
            "/v1/fleet/runs/{id}/credential/status",
            post(|| async { StatusCode::NO_CONTENT }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let result = NodeApi::new(&format!("http://{address}"))
            .run_credential(uuid::Uuid::new_v4(), "run-token", 1)
            .await;
        server.abort();
        assert!(matches!(result, Ok(None)));
    }
}
