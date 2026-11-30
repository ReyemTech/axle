//! Claude Code's cross-session inbox socket (Claude Code 2.1.224+, macOS and Linux). Each
//! session binds a Unix socket and exports it as `CLAUDE_CODE_MESSAGING_SOCKET` (with a
//! per-session `CLAUDE_CODE_MESSAGING_TOKEN` from 2.1.228). A newline-delimited JSON
//! message written to it reaches the session; an idle session starts a new turn with it.
//!
//! The wire format is the one Claude Code itself prints in its `--debug` log ("Inject
//! messages"): an optional auth line, then one user line, each a JSON object on its own line:
//!
//! ```text
//! {"type":"auth","token":"<CLAUDE_CODE_MESSAGING_TOKEN>"}
//! {"type":"user","message":{"role":"user","content":"<text>"}}
//! ```
//!
//! The socket sends no receipt to a sender that gives no reply address, so a message the
//! user's inbound policy holds (`crossSessionInbound: hold`, a `bypassPermissions` session)
//! or refuses looks like a delivered one from here. Axle records it as sent; the session
//! then never claims, and the reservation expires as for any unanswered wake. The policy is
//! the user's and is never changed.
//!
//! Where the socket comes from, in order:
//! 1. `~/.axl/sessions/<harness-pid>.wake.json` (0600), written by `axl hook` from the
//!    hook's environment, accepted only when its `session_id` is this bridge's session (a
//!    file a crashed session left under a reused pid is ignored);
//! 2. this bridge's own `CLAUDE_CODE_MESSAGING_SOCKET`, when Claude Code passed it to the MCP
//!    server's environment.
//!
//! The token is never sent to the Axle server and never logged.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

use super::absolute;
use crate::bridge::project::Env;
use crate::bridge::session_file;
use crate::bridge::wake::{PokeOutcome, WakeAdapter};
use crate::domain::{SessionId, TurnState, WakeChannel};

/// The environment variable Claude Code exports the socket path in.
pub const SOCKET_ENV: &str = "CLAUDE_CODE_MESSAGING_SOCKET";
/// The environment variable Claude Code exports the per-session token in.
pub const TOKEN_ENV: &str = "CLAUDE_CODE_MESSAGING_TOKEN";

/// How long `check` waits for the socket to accept a connection.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);
/// How long connecting and writing one wake may take. Claude Code itself closes a
/// connection that sends no complete line within 30 s; the bridge's own 30 s ceiling on a
/// poke sits above this.
const POKE_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// The socket (and token) from the bridge's own environment, if Claude Code set it there.
#[derive(Clone, Default)]
pub struct EnvSocket {
    socket: Option<PathBuf>,
    token: Option<String>,
}

impl EnvSocket {
    pub fn from_env(env: &Env) -> Self {
        Self {
            socket: env.get(SOCKET_ENV).and_then(absolute),
            token: env.get(TOKEN_ENV).map(str::to_string),
        }
    }

    /// No socket from the environment.
    pub fn none() -> Self {
        Self::default()
    }
}

/// Where one poke goes.
struct Target {
    socket: PathBuf,
    token: Option<String>,
}

/// Wakes an idle Claude Code session through its inbox socket.
pub struct ClaudeSocketAdapter {
    home: PathBuf,
    harness_pid: u32,
    session: SessionId,
    env: EnvSocket,
}

impl ClaudeSocketAdapter {
    pub fn new(home: PathBuf, harness_pid: u32, session: SessionId, env: EnvSocket) -> Self {
        Self {
            home,
            harness_pid,
            session,
            env,
        }
    }

    /// The socket to use now: the wake file written for this session, else the bridge's
    /// environment. A wake file for another session is ignored.
    fn target(&self) -> Option<Target> {
        let from_file =
            session_file::read_wake(&session_file::wake_path(&self.home, self.harness_pid))
                .filter(|w| w.session_id == self.session)
                .and_then(|w| {
                    w.claude_socket()
                        .filter(|(socket, _)| socket.is_absolute())
                        .map(|(socket, token)| Target {
                            socket: socket.to_path_buf(),
                            token: token.map(str::to_string),
                        })
                });
        if let Some(t) = from_file {
            return Some(t);
        }
        self.env.socket.clone().map(|socket| Target {
            socket,
            token: self.env.token.clone(),
        })
    }
}

/// The bytes one wake sends: the auth line when there is a token, then the message line.
/// Fields are serialised in the order Claude Code documents them (`type` first).
pub fn wire_lines(token: Option<&str>, text: &str) -> String {
    #[derive(Serialize)]
    struct Auth<'a> {
        r#type: &'static str,
        token: &'a str,
    }
    #[derive(Serialize)]
    struct Message<'a> {
        role: &'static str,
        content: &'a str,
    }
    #[derive(Serialize)]
    struct User<'a> {
        r#type: &'static str,
        message: Message<'a>,
    }
    let mut out = String::new();
    if let Some(token) = token {
        out.push_str(&line(&Auth {
            r#type: "auth",
            token,
        }));
    }
    out.push_str(&line(&User {
        r#type: "user",
        message: Message {
            role: "user",
            content: text,
        },
    }));
    out
}

/// One JSON object followed by a newline.
fn line<T: Serialize>(value: &T) -> String {
    // Serialising these plain string structs cannot fail.
    let mut s = serde_json::to_string(value).unwrap_or_default();
    s.push('\n');
    s
}

#[async_trait]
impl WakeAdapter for ClaudeSocketAdapter {
    fn channel(&self) -> WakeChannel {
        WakeChannel::ClaudeSocket
    }

    async fn check(&self) -> bool {
        let Some(target) = self.target() else {
            return false;
        };
        // Connect and hang up without a line: Claude Code drops such a connection.
        matches!(
            tokio::time::timeout(CHECK_TIMEOUT, UnixStream::connect(&target.socket)).await,
            Ok(Ok(_))
        )
    }

    async fn turn_state(&self) -> Option<TurnState> {
        // The hooks report Claude Code's turn state.
        None
    }

    async fn poke(&self, text: &str) -> PokeOutcome {
        let Some(target) = self.target() else {
            return PokeOutcome::Failed("no Claude Code inbox socket for this session".into());
        };
        let lines = wire_lines(target.token.as_deref(), text);
        let send = async {
            let mut stream = UnixStream::connect(&target.socket).await?;
            stream.write_all(lines.as_bytes()).await?;
            stream.flush().await?;
            stream.shutdown().await
        };
        match tokio::time::timeout(POKE_IO_TIMEOUT, send).await {
            Ok(Ok(())) => PokeOutcome::Sent,
            // The error names the I/O failure only; the token is not in it.
            Ok(Err(e)) => {
                PokeOutcome::Failed(format!("cannot write to the Claude Code inbox socket: {e}"))
            }
            Err(_) => PokeOutcome::Failed(
                "the Claude Code inbox socket did not take the wake in time".into(),
            ),
        }
    }
}
