//! The live wake adapters (wake-up spec, "Wake path, end to end (phase 1)"; harness
//! adapters design): one per harness that has a way to start a turn in an idle session from
//! outside. A harness without one keeps `NoneAdapter` and is never reserved for a wake.
//! Claude Code's adapter tries its inbox socket first, then (in Claude Agent SDK hosts) the
//! `asyncRewake` Stop hook.

pub mod claude;
pub mod codex;
pub mod opencode;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::project::Env;
use super::wake::{NoneAdapter, WakeAdapter, wake_loop};
use super::{Bridge, Config, opencode_api};
use crate::domain::{SessionId, TurnState, WakeChannel};

pub use claude::{ClaudeAdapter, ClaudeRewake, ClaudeSocketAdapter};
pub use codex::CodexAdapter;
pub use opencode::OpencodeSession;

/// The environment variable naming the OpenCode server `opencode api` talks to.
pub const OPENCODE_SERVER_ENV: &str = "AXL_OPENCODE_SERVER";
/// How often newly mapped OpenCode chats are picked up.
const CHAT_SCAN: Duration = Duration::from_secs(5);
/// How often each OpenCode chat's turn state is polled.
const CHAT_POLL: Duration = Duration::from_secs(1);
/// Polls after which an unchanged turn state is reported again.
const REPORT_EVERY: u32 = 30;

/// The adapter for this bridge's harness. `harness_pid` is the bridge's parent, the
/// harness process whose hooks write `<pid>.wake.json` and `<pid>.rewake.json`.
pub fn select_adapter(config: &Config, env: &Env, harness_pid: u32) -> Box<dyn WakeAdapter> {
    match (config.harness.as_str(), &config.home) {
        ("claude-code", Some(home)) => Box::new(ClaudeAdapter::new(
            ClaudeSocketAdapter::new(
                home.clone(),
                harness_pid,
                config.session_id,
                claude::EnvSocket::from_env(env),
            ),
            ClaudeRewake::new(home.clone(), harness_pid, config.session_id),
        )),
        ("codex", Some(home)) => Box::new(CodexAdapter::new(
            codex::find_codex(env.get("PATH")),
            home.clone(),
            harness_pid,
            config.session_id,
            env,
        )),
        // OpenCode wakes each chat session through its own `OpencodeSession`
        // (`opencode_wakes`); the process session itself has no chat to wake.
        _ => Box::new(NoneAdapter),
    }
}

/// OpenCode's wakes: for each chat session this process has mapped, a wake listener that
/// wakes only its own chat, and a watcher that reports the chat's turn state and channel.
/// The version is checked once; below the minimum (or when it cannot be read) nothing
/// starts and every chat reports `wake: none`.
pub async fn opencode_wakes(bridge: Bridge, env: Env) {
    let path = env.get("PATH").map(std::ffi::OsString::from);
    let Some(bin) = opencode_api::find_bin(&env, path.as_deref()) else {
        eprintln!("axl: OpenCode wake is off: no opencode binary on PATH (set AXL_OPENCODE_BIN)");
        return;
    };
    let gate = opencode::gate_for(opencode_api::version_output(&bin).await);
    if let Some(reason) = gate.reason() {
        eprintln!("axl: OpenCode wake is off: {reason}");
        return;
    }
    let http = match reqwest::Client::builder()
        .default_headers(bridge.inner.config.client_headers())
        .timeout(super::HTTP_TIMEOUT)
        .build()
    {
        Ok(h) => h,
        Err(e) => {
            bridge.problem(&format!(
                "cannot build an HTTP client for OpenCode wakes: {e}"
            ));
            return;
        }
    };
    let gate = Arc::new(gate);
    let server = env.get(OPENCODE_SERVER_ENV).map(String::from);
    let request = opencode_api::opencode_api_runner(bin, server);
    let chats = bridge.chats();
    let mut running: HashMap<_, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut tick = tokio::time::interval(CHAT_SCAN);
    loop {
        tick.tick().await;
        // Only chats seen within the native idle window keep a worker (poll, turn reports
        // and wake stream); an idle chat's worker stops, its mapping stays.
        let mapped = bridge.active_chat_sessions();
        running.retain(|session, task| {
            let keep = mapped.contains(session);
            if !keep {
                task.abort();
                bridge.set_wake_channel(*session, WakeChannel::None);
            }
            keep
        });
        for session in mapped {
            running.entry(session).or_insert_with(|| {
                let chat = Arc::new(OpencodeSession::new(
                    session,
                    chats.clone(),
                    request.clone(),
                    gate.clone(),
                ));
                let adapter: Arc<dyn WakeAdapter> = chat.clone();
                let (bridge, http) = (bridge.clone(), http.clone());
                tokio::spawn(async move {
                    tokio::join!(
                        wake_loop(bridge.clone(), adapter, session),
                        watch_chat(bridge, chat, session, http),
                    );
                })
            });
        }
    }
}

/// Polls one chat every `CHAT_POLL`. Each poll sets the chat session's advertised channel
/// (`none` after three failed polls, so heartbeats stop advertising a gone API), and a
/// turn change is reported to the server as that session's own (`POST /v1/turn`, stamped
/// when the change was seen), re-sent every `REPORT_EVERY` polls in case one was lost.
async fn watch_chat(
    bridge: Bridge,
    chat: Arc<OpencodeSession>,
    session: SessionId,
    http: reqwest::Client,
) {
    let mut last: Option<(TurnState, String)> = None;
    let mut polls_since_report = 0u32;
    let mut tick = tokio::time::interval(CHAT_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let state = chat.poll().await;
        let channel = if chat.healthy() {
            WakeChannel::OpencodeApi
        } else {
            WakeChannel::None
        };
        bridge.set_wake_channel(session, channel);
        let Some(state) = state else {
            continue;
        };
        let changed = last.as_ref().map(|(s, _)| *s) != Some(state);
        if changed {
            let at = time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            last = Some((state, at));
        }
        polls_since_report += 1;
        if !changed && polls_since_report < REPORT_EVERY {
            continue;
        }
        polls_since_report = 0;
        let Some((state, at)) = &last else { continue };
        let body = json!({ "session_id": session, "state": state, "at": at });
        if let Err(e) = bridge.post(&http, "turn", body).await {
            // Sent again on the next poll.
            polls_since_report = REPORT_EVERY;
            if let super::Rejected::Other(reason) = e {
                bridge.problem(&reason);
            }
        }
    }
}

/// `path` as given, when it is absolute; a relative socket path is not trusted.
fn absolute(path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path);
    path.is_absolute().then_some(path)
}
