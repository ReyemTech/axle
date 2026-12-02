//! OpenCode's wake channel (`opencode-api`), through OpenCode's experimental `/api` routes
//! reached with `opencode api` (`bridge::opencode_api`).
//!
//! One OpenCode bridge serves many chats, each its own Axle session (`bridge::natives`).
//! Each mapped chat gets its own `OpencodeSession`, which wakes that chat by its own
//! OpenCode session id and no other. The bridge shares one poll of the active-session set
//! across all chat watchers:
//!
//! - busy or idle: `GET /api/session/active` lists the chats with a running turn;
//! - idle: `POST /api/session/<id>/prompt {text, delivery:"queue"}` starts a turn;
//! - busy, when the wake may steer (human mail, or review/CI on a task the session owns):
//!   the same call with `delivery:"steer"`; any other wake is sent with `delivery:"queue"`,
//!   which OpenCode keeps until the running turn ends, so it is never dropped.
//!
//! The bridge reports each chat's state to the server as that chat's own (`POST /v1/turn`),
//! so the server routes idle chats and defers wakes for busy ones (`pending_wakes`). A wake
//! may make an on-demand probe to select queue versus steer; recurring state reads share one
//! active-session poll across the bridge.
//!
//! It fails closed: below OpenCode 2.0.0, with an unreadable version, or after three
//! shared poll failures in a row the channel reports `none` and the chat stays pull only.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{Value, json};

use crate::bridge::opencode_api::{ApiError, OpencodeRequest};
use crate::bridge::wake::{Delivery, Gate, PokeOutcome, Version, WakeAdapter, WakeValidity};
use crate::domain::{SessionId, TurnState, WakeChannel};

/// The oldest OpenCode whose `/api/session` routes Axle uses.
pub const MINIMUM: Version = Version(2, 0, 0);
/// Failed probes in a row after which the channel is off until a probe works again.
pub const MAX_FAILED_POLLS: u32 = 3;
const AUTONOMY_VALIDITY_POLL: Duration = Duration::from_secs(5);
const AUTONOMY_HOLD_MAX: Duration = Duration::from_secs(15 * 60);

/// OpenCode prompt IDs only require the `msg_` prefix. Replacing punctuation keeps the
/// Axle wake ID stable and path-safe so a later cancellation can address the same inbox row.
fn autonomy_prompt_id(wake_id: &str) -> String {
    let suffix: String = wake_id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    format!("msg_axl_{suffix}")
}

/// The gate for `opencode --version`'s output (`wake::Gate`, fail closed).
pub fn gate_for(output: Result<String, ApiError>) -> Gate {
    match output {
        Err(e) => Gate::ProbeFailed(e.to_string()),
        Ok(text) => Gate::check(Version::find(&text), MINIMUM),
    }
}

/// The `OpenCode wake` value of `axl status`, in the Codex row's shape.
pub fn gate_status(gate: &Gate) -> String {
    match gate {
        Gate::Supported { version } => {
            format!("opencode-api (OpenCode {version}, minimum {MINIMUM})")
        }
        other => format!(
            "none: {}; chats stay pull only",
            other.reason().unwrap_or_default()
        ),
    }
}

/// The OpenCode session id each Axle chat session was mapped from in this process. Filled
/// only from a chat's own MCP requests, so a session is woken only through its own chat.
pub type Chats = Arc<StdMutex<HashMap<SessionId, String>>>;

/// Whether `id` is an OpenCode session id Axle will put in a path: `ses` and then only
/// ASCII letters, digits, `_` or `-`.
pub fn plausible_session_id(id: &str) -> bool {
    id.starts_with("ses")
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// What `GET /api/session/active` says about one chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Busy,
    Idle,
}

/// One shared read of OpenCode's active-session endpoint. `successful` distinguishes an
/// empty active set from a failed request; the previous set is retained on failure so a
/// transient error does not fabricate idle transitions.
#[derive(Debug, Clone)]
pub struct ActivePoll {
    pub active: HashSet<String>,
    pub failures: u32,
    pub successful: bool,
}

/// Reads `/api/session/active`'s reply (`{"data": {"<session id>": …}}`) for `id`.
pub fn parse_active(reply: &str, id: &str) -> Result<Probe, ApiError> {
    let active = parse_active_sessions(reply)?;
    Ok(if active.contains(id) {
        Probe::Busy
    } else {
        Probe::Idle
    })
}

/// Reads all active native session IDs from `/api/session/active`.
pub fn parse_active_sessions(reply: &str) -> Result<HashSet<String>, ApiError> {
    let value: Value =
        serde_json::from_str(reply).map_err(|e| ApiError::BadReply(e.to_string()))?;
    let data = value
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::BadReply("no `data` object".into()))?;
    Ok(data.keys().cloned().collect())
}

/// The wake channel of one OpenCode chat (one Axle session).
pub struct OpencodeSession {
    session: SessionId,
    chats: Chats,
    request: OpencodeRequest,
    gate: Arc<Gate>,
    failed_polls: AtomicU32,
}

impl OpencodeSession {
    pub fn new(
        session: SessionId,
        chats: Chats,
        request: OpencodeRequest,
        gate: Arc<Gate>,
    ) -> Self {
        Self {
            session,
            chats,
            request,
            gate,
            failed_polls: AtomicU32::new(0),
        }
    }

    /// The OpenCode session id this Axle session was mapped from, when it is one.
    fn native(&self) -> Option<String> {
        self.chats
            .lock()
            .expect("chats lock")
            .get(&self.session)
            .filter(|id| plausible_session_id(id))
            .cloned()
    }

    /// The validated OpenCode session id mapped to this Axle session.
    pub fn native_session_id(&self) -> Option<String> {
        self.native()
    }

    /// Whether the chat has a running turn; counts failures toward closing the channel.
    pub async fn probe(&self, native: &str) -> Result<Probe, ApiError> {
        let reply = (self.request)(Method::GET, "/api/session/active", None).await;
        let probe = reply.and_then(|r| parse_active(&r, native));
        match &probe {
            Ok(_) => self.failed_polls.store(0, Ordering::Relaxed),
            Err(_) => {
                self.failed_polls.fetch_add(1, Ordering::Relaxed);
            }
        }
        probe
    }

    async fn cancel_autonomy_prompt(&self, native: &str, inbox_id: &str) -> Result<(), ApiError> {
        let path = format!("/api/session/{native}/inbox/{inbox_id}");
        (self.request)(Method::DELETE, &path, None)
            .await
            .map(|_| ())
    }

    /// A successful bridge-wide poll confirms the same API is answering and recovers the
    /// channel from failures accumulated by on-demand probes.
    pub fn reset_failed_polls(&self) {
        self.failed_polls.store(0, Ordering::Relaxed);
    }

    /// Delivers `text`: starts a turn when the chat is idle, steers a busy one when
    /// `steer_ok`, and otherwise queues it behind the running turn.
    pub async fn send(&self, text: &str, steer_ok: bool) -> PokeOutcome {
        if let Some(reason) = self.gate.reason() {
            return PokeOutcome::Refused(format!("OpenCode wake is off: {reason}"));
        }
        let Some(native) = self.native() else {
            return PokeOutcome::Refused("no OpenCode chat is mapped to this session".into());
        };
        let delivery = match self.probe(&native).await {
            Err(e) => return PokeOutcome::Failed(e.to_string()),
            Ok(Probe::Idle) => "queue",
            Ok(Probe::Busy) if steer_ok => "steer",
            // OpenCode holds a queued prompt until the turn ends: it waits, never steers.
            Ok(Probe::Busy) => "queue",
        };
        let path = format!("/api/session/{native}/prompt");
        let body = json!({ "text": text, "delivery": delivery }).to_string();
        match (self.request)(Method::POST, &path, Some(body)).await {
            Ok(_) => PokeOutcome::Sent,
            Err(e) => PokeOutcome::Failed(e.to_string()),
        }
    }
}

impl OpencodeSession {
    /// One poll of the chat's turn state: `None` when the chat is unmapped, the version is
    /// unsupported or the API did not answer (which counts toward turning the channel off).
    pub async fn poll(&self) -> Option<TurnState> {
        if !self.gate.supported() {
            return None;
        }
        let native = self.native()?;
        match self.probe(&native).await.ok()? {
            Probe::Busy => Some(TurnState::Busy),
            Probe::Idle => Some(TurnState::Idle),
        }
    }

    /// Whether the channel is on: supported, mapped, and fewer than three failed probes in
    /// a row. Reads no API.
    pub fn healthy(&self) -> bool {
        self.gate.supported()
            && self.native().is_some()
            && self.failed_polls.load(Ordering::Relaxed) < MAX_FAILED_POLLS
    }
}

#[async_trait]
impl WakeAdapter for OpencodeSession {
    fn channel(&self) -> WakeChannel {
        WakeChannel::OpencodeApi
    }

    /// On when the version is supported, the chat is mapped and the API answers (or has
    /// failed fewer than three times in a row).
    async fn check(&self) -> bool {
        if !self.gate.supported() {
            return false;
        }
        let Some(native) = self.native() else {
            return false;
        };
        let _ = self.probe(&native).await;
        self.healthy()
    }

    async fn turn_state(&self) -> Option<TurnState> {
        self.poll().await
    }

    async fn poke(&self, text: &str) -> PokeOutcome {
        self.send(text, false).await
    }

    /// Starts a turn when idle; steers a busy turn only when the server set `steer_ok`,
    /// otherwise queues behind it.
    async fn deliver(&self, d: &Delivery) -> PokeOutcome {
        self.send(&d.text, d.steer_ok).await
    }

    async fn deliver_guarded(
        &self,
        d: &Delivery,
        validity: &dyn WakeValidity,
    ) -> Option<PokeOutcome> {
        if !validity.autonomy() {
            return Some(self.deliver(d).await);
        }
        if let Some(reason) = self.gate.reason() {
            return Some(PokeOutcome::Refused(format!(
                "OpenCode wake is off: {reason}"
            )));
        }
        let Some(native) = self.native() else {
            return Some(PokeOutcome::Refused(
                "no OpenCode chat is mapped to this session".into(),
            ));
        };
        loop {
            if !validity.is_valid().await {
                return None;
            }
            match self.probe(&native).await {
                Err(e) => return Some(PokeOutcome::Failed(e.to_string())),
                Ok(Probe::Busy) => {
                    tokio::select! {
                        biased;
                        () = validity.cancelled() => return None,
                        _ = tokio::time::sleep(AUTONOMY_VALIDITY_POLL) => {}
                    }
                }
                Ok(Probe::Idle) => {
                    // Revalidate after the busy wait and immediately before the POST. Give
                    // OpenCode a stable inbox id so a cancellation can remove the prompt if
                    // a turn becomes busy between this probe and the submission.
                    if !validity.is_valid().await {
                        return None;
                    }
                    let path = format!("/api/session/{native}/prompt");
                    let inbox_id = autonomy_prompt_id(&d.id);
                    let body = json!({
                        "id": inbox_id.clone(),
                        "text": d.text,
                        "delivery": "queue"
                    })
                    .to_string();
                    let submit = (self.request)(Method::POST, &path, Some(body));
                    tokio::pin!(submit);
                    let submit_started = std::sync::atomic::AtomicBool::new(false);
                    let result = tokio::select! {
                        biased;
                        () = validity.cancelled() => {
                            if !submit_started.load(Ordering::SeqCst) {
                                return None;
                            }
                            // Keep the POST alive so DELETE cannot overtake admission. Even
                            // when the response is lost, delete the stable id afterward.
                            let _ = submit.await;
                            if let Err(e) = self.cancel_autonomy_prompt(&native, &inbox_id).await {
                                return Some(PokeOutcome::Failed(format!(
                                    "could not cancel the queued OpenCode autonomy prompt: {e}"
                                )));
                            }
                            return None;
                        }
                        result = async {
                            submit_started.store(true, Ordering::SeqCst);
                            submit.as_mut().await
                        } => result,
                    };
                    return match result {
                        Ok(_) if !validity.is_valid().await => {
                            match self.cancel_autonomy_prompt(&native, &inbox_id).await {
                                Ok(()) => None,
                                Err(e) => Some(PokeOutcome::Failed(format!(
                                    "could not cancel the queued OpenCode autonomy prompt: {e}"
                                ))),
                            }
                        }
                        Ok(_) => Some(PokeOutcome::Sent),
                        Err(_) if !validity.is_valid().await => {
                            match self.cancel_autonomy_prompt(&native, &inbox_id).await {
                                Ok(()) => None,
                                Err(e) => Some(PokeOutcome::Failed(format!(
                                    "could not cancel the queued OpenCode autonomy prompt: {e}"
                                ))),
                            }
                        }
                        Err(e) => Some(PokeOutcome::Failed(e.to_string())),
                    };
                }
            }
        }
    }

    async fn cancel_delivery(&self, id: &str) -> Result<(), String> {
        let Some(native) = self.native() else {
            return Ok(());
        };
        let inbox_id = autonomy_prompt_id(id);
        self.cancel_autonomy_prompt(&native, &inbox_id)
            .await
            .map_err(|e| e.to_string())
    }

    fn guarded_timeout(&self, validity: &dyn WakeValidity) -> Duration {
        if validity.autonomy() {
            AUTONOMY_HOLD_MAX + Duration::from_secs(60)
        } else {
            self.deliver_timeout()
        }
    }

    fn reason(&self) -> Option<String> {
        if let Some(why) = self.gate.reason() {
            return Some(format!("OpenCode: {why}"));
        }
        if self.native().is_none() {
            return Some("no OpenCode chat is mapped to this session".into());
        }
        (!self.healthy()).then(|| "the OpenCode API stopped answering".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_with_path_characters_are_refused() {
        assert!(plausible_session_id("ses_abc123XYZ"));
        assert!(!plausible_session_id("ses/../x"));
        assert!(!plausible_session_id("ses?x=1"));
        assert!(!plausible_session_id("abc"));
    }
}
