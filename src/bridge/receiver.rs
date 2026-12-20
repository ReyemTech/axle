//! The client side of the receiver lease (harness adapters design, "Receiver lease"): what
//! `axl watch` uses to claim and renew `POST /v1/receiver` for one session, to report a
//! wake it printed, and to check an autonomy wake before printing it.
//!
//! Every call names the session and this watcher's own `receiver_id`; the server decides
//! the claim with one guarded write, so of two racing watchers exactly one holds the lease.

use std::time::Duration;

use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;

use crate::domain::{SessionId, TaskId};

/// The lease a watcher asks for. It renews well inside it ([`RENEW`]).
pub const LEASE_TTL_S: u64 = 30;
/// How often a watcher renews its lease.
pub const RENEW: Duration = Duration::from_secs(10);
/// The longest one request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// What a claim found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverClaim {
    /// This watcher holds the lease for `ttl_s` more seconds unless it renews.
    Held { ttl_s: i64 },
    /// Another watcher holds an unexpired lease, for `ttl_s` more seconds unless it renews.
    Taken { ttl_s: i64 },
}

/// Why a request did not get an answer about the lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    /// The server does not know this session for this token (or has no such route).
    NotFound,
    /// The server could not be reached, or did not answer in time. Worth retrying.
    Unreachable(String),
    /// The server refused the request (bad token, too old a client, a bad request).
    Other(String),
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rejected::NotFound => f.write_str("the axle server does not know this session"),
            Rejected::Unreachable(e) | Rejected::Other(e) => f.write_str(e),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ClaimBody {
    #[serde(default)]
    ttl_s: i64,
}

/// The server's answer to [`ReceiverClient::pending`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Pending {
    /// Whether the session should be woken now.
    pub wake: bool,
    /// How many messages would wake it.
    #[serde(default)]
    pub count: u32,
    /// How many undelivered direct messages are newer than the cursor, whatever the rules
    /// say (`None` from a server that does not send it).
    #[serde(default)]
    pub newer: Option<u32>,
    /// How many would wake it but are held for now (paused, quiet hours, busy): reconcile
    /// again later. 0 from a server that does not send it.
    #[serde(default)]
    pub held: u32,
    /// The newest message the server considered: the next cursor once printed.
    #[serde(default)]
    pub cursor: Option<String>,
}

/// What a server from before the `X-Axl-Session` header answers a `/v1/events` request
/// (or a `/v1/session`, `/v1/project`, `/v1/leases`, `/v1/inbox/summary` or `/v1/tasks`
/// read) without `?session=`: axum's rejection of its `Query<SessionQuery>`.
const OLD_SERVER_REJECTION: &str = "missing field `session`";

/// Whether a 400's `body` is a server from before the `X-Axl-Session` header refusing a
/// request that named the session only in the header.
pub fn is_old_server_rejection(body: &str) -> bool {
    body.contains(OLD_SERVER_REJECTION)
}

/// Why a server from before the header refuses the session reads of the hooks and
/// `axl status`.
pub const SERVER_LACKS_SESSION_HEADER: &str = "the Axle server is older than this axl (it \
     does not read the X-Axl-Session header): upgrade the server to the same version (or later)";

/// Why a server from before the header cannot be subscribed to.
pub const SERVER_TOO_OLD: &str = "the Axle server is older than this axl (it does not read \
     the X-Axl-Session header): upgrade the server to the same version (or later) to get \
     wake-ups";

/// The answer [`open_events`] got.
#[derive(Debug)]
pub enum EventsReply {
    /// The response, whatever its status, body unread.
    Response(reqwest::Response),
    /// A server from before the `X-Axl-Session` header ([`SERVER_TOO_OLD`]).
    TooOld,
    /// Any other 400, with its body (already read).
    BadRequest(String),
}

/// Opens `session`'s `/v1/events` stream on `server_url` (no trailing `/`), with the
/// replay asked for first, if any. The session goes in the `X-Axl-Session` header, never
/// in the URL; a server too old to read it is told apart by its 400 ([`EventsReply::TooOld`]).
/// A send error never carries the URL.
pub async fn open_events(
    stream_http: &reqwest::Client,
    server_url: &str,
    token: &str,
    session: SessionId,
    replay: Option<super::reexec::Replay>,
) -> Result<EventsReply, reqwest::Error> {
    use super::reexec::Replay;
    let url = match replay {
        Some(Replay::From(at)) => format!("{server_url}/v1/events?replay_from={at}"),
        Some(Replay::Window(ms)) => format!("{server_url}/v1/events?replay_ms={ms}"),
        None => format!("{server_url}/v1/events"),
    };
    let res = stream_http
        .get(url)
        .header(crate::shared::protocol::SESSION_HEADER, session.to_string())
        .bearer_auth(token)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if res.status() != StatusCode::BAD_REQUEST {
        return Ok(EventsReply::Response(res));
    }
    let body = res.text().await.unwrap_or_default();
    Ok(if is_old_server_rejection(&body) {
        EventsReply::TooOld
    } else {
        EventsReply::BadRequest(body)
    })
}

/// One watcher's connection to its session's receiver lease.
#[derive(Clone)]
pub struct ReceiverClient {
    http: reqwest::Client,
    /// Without a trailing `/`.
    server_url: String,
    token: String,
    session: SessionId,
    receiver_id: String,
}

impl std::fmt::Debug for ReceiverClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReceiverClient")
            .field("server_url", &self.server_url)
            .field("token", &"[redacted]")
            .field("session", &self.session)
            .field("receiver_id", &self.receiver_id)
            .finish()
    }
}

impl ReceiverClient {
    /// A client for `session` on `server_url`, as `receiver_id`, sending `headers` (the
    /// client version and scope) on every request.
    pub fn new(
        server_url: &str,
        token: String,
        session: SessionId,
        receiver_id: String,
        headers: reqwest::header::HeaderMap,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Self {
            http,
            server_url: server_url.trim_end_matches('/').to_string(),
            token,
            session,
            receiver_id,
        })
    }

    /// A fresh receiver id for this process: `watch-<pid>-<uuid>`.
    pub fn new_receiver_id() -> String {
        format!("watch-{}-{}", std::process::id(), uuid::Uuid::now_v7())
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn receiver_id(&self) -> &str {
        &self.receiver_id
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Claims the lease. With `replace`, takes it over from a live holder (a re-armed
    /// `--rewake` waiter of the same session); without, it is `Taken` while another watcher
    /// holds an unexpired lease. Claiming again as the holder renews.
    pub async fn claim(&self, replace: bool) -> Result<ReceiverClaim, Rejected> {
        let body = json!({
            "session_id": self.session,
            "receiver_id": self.receiver_id,
            "ttl_s": LEASE_TTL_S,
            "replace": replace,
        });
        let res = self.post("receiver", &body).await?;
        let status = res.status();
        if status.is_success() || status == StatusCode::CONFLICT {
            let ttl_s = res.json::<ClaimBody>().await.map_or(0, |b| b.ttl_s);
            return Ok(if status.is_success() {
                ReceiverClaim::Held { ttl_s }
            } else {
                ReceiverClaim::Taken { ttl_s }
            });
        }
        Err(refusal(status, res).await)
    }

    /// Renews the lease: `true` while this watcher holds it (again, if it had lapsed and
    /// nobody took it), `false` once another watcher has taken it over.
    pub async fn renew(&self) -> Result<bool, Rejected> {
        Ok(matches!(
            self.claim(false).await?,
            ReceiverClaim::Held { .. }
        ))
    }

    /// Gives the lease up (`DELETE /v1/receiver`), so the next watcher can claim it at once
    /// and the session stops counting as wakeable through this one. The server clears it
    /// only while this watcher holds it: `false` when another holds it now (or none does).
    /// Never call it after a takeover is known; it would be a no-op anyway.
    pub async fn release(&self) -> Result<bool, Rejected> {
        let url = format!("{}/v1/receiver", self.server_url);
        let body = json!({ "session_id": self.session, "receiver_id": self.receiver_id });
        let res = self
            .http
            .delete(url)
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                Rejected::Unreachable(format!("axle server unreachable: {}", e.without_url()))
            })?;
        let status = res.status();
        if !status.is_success() {
            return Err(refusal(status, res).await);
        }
        Ok(res
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| v.get("released").and_then(serde_json::Value::as_bool))
            .unwrap_or(false))
    }

    /// Asks the server whether direct mail newer than `after` (a message id) would wake the
    /// session now (`POST /v1/receiver/pending`), by the router's rules. `Ok(None)` when this
    /// watcher no longer holds the lease (`409`): it must print nothing.
    pub async fn pending(&self, after: Option<&str>) -> Result<Option<Pending>, Rejected> {
        let body = json!({
            "session_id": self.session,
            "receiver_id": self.receiver_id,
            "after": after,
        });
        let res = self.post("receiver/pending", &body).await?;
        let status = res.status();
        if status == StatusCode::CONFLICT {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(refusal(status, res).await);
        }
        res.json::<Pending>()
            .await
            .map(Some)
            .map_err(|e| Rejected::Other(format!("bad pending answer: {}", e.without_url())))
    }

    /// Reports that this watcher printed a wake (`POST /v1/wake/result`, outcome `sent`).
    /// A wake the server did not route (`404`) is not an error worth reporting.
    pub async fn report_sent(&self, task: Option<TaskId>) -> Result<(), Rejected> {
        let body = json!({
            "session_id": self.session,
            "task_id": task,
            "outcome": "sent",
        });
        let res = self.post("wake/result", &body).await?;
        let status = res.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(refusal(status, res).await)
    }

    /// Whether an autonomy wake still owns a live reservation (`POST /v1/wake/validate`).
    /// Anything but a clear `true` fails closed.
    pub async fn validate_wake(&self, wake_id: &str) -> bool {
        let body = json!({ "session_id": self.session, "wake_id": wake_id });
        let Ok(res) = self.post("wake/validate", &body).await else {
            return false;
        };
        if !res.status().is_success() {
            return false;
        }
        res.json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| v.get("valid").and_then(serde_json::Value::as_bool))
            .unwrap_or(false)
    }

    /// Opens the session's `/v1/events` stream. The response is returned once its headers
    /// arrive, so the subscription exists before this returns.
    pub async fn events(
        &self,
        stream_http: &reqwest::Client,
    ) -> Result<reqwest::Response, Rejected> {
        // The session goes in a header, never the URL.
        let reply = open_events(
            stream_http,
            &self.server_url,
            &self.token,
            self.session,
            None,
        )
        .await
        .map_err(|e| Rejected::Unreachable(format!("axle server unreachable: {e}")))?;
        let res = match reply {
            EventsReply::Response(res) => res,
            EventsReply::TooOld => return Err(Rejected::Other(SERVER_TOO_OLD.to_string())),
            EventsReply::BadRequest(body) => {
                let detail: String = body.chars().take(200).collect();
                return Err(Rejected::Other(format!(
                    "axle server answered {}: {detail}",
                    StatusCode::BAD_REQUEST
                )));
            }
        };
        let status = res.status();
        if status.is_success() {
            return Ok(res);
        }
        Err(refusal(status, res).await)
    }

    async fn post(
        &self,
        what: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response, Rejected> {
        let url = format!("{}/v1/{what}", self.server_url);
        self.http
            .post(url)
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                Rejected::Unreachable(format!("axle server unreachable: {}", e.without_url()))
            })
    }
}

/// Why a non-success reply refused the request. Never carries the URL or the token.
async fn refusal(status: StatusCode, res: reqwest::Response) -> Rejected {
    if status == StatusCode::NOT_FOUND {
        return Rejected::NotFound;
    }
    if status == StatusCode::UPGRADE_REQUIRED {
        return Rejected::Other(format!(
            "this axl ({}) is older than the axle server accepts; run `axl upgrade`",
            crate::version::VERSION
        ));
    }
    if status.is_server_error() {
        return Rejected::Unreachable(format!("axle server answered {status}"));
    }
    let detail: String = res
        .text()
        .await
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    Rejected::Other(format!("axle server answered {status}: {detail}"))
}
