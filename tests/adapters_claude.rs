//! The Claude Code inbox-socket wake adapter against a recording Unix socket.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axle::bridge::Config;
use axle::bridge::adapters::claude::{
    ClaudeAdapter, ClaudeRewake, ClaudeSocketAdapter, EnvSocket, wire_lines,
};
use axle::bridge::adapters::select_adapter;
use axle::bridge::project::Env;
use axle::bridge::session_file::{self, ChannelRecord, RewakeFile, WakeFile};
use axle::bridge::wake::{PokeOutcome, WakeAdapter};
use axle::domain::{SessionId, WakeChannel};
use tokio::io::AsyncReadExt;
use tokio::net::UnixListener;

const PID: u32 = 4242;

/// A short temp directory: Unix socket paths are limited to about 104 bytes, and macOS's
/// per-user temp directory is long.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let mut bytes = [0u8; 6];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = PathBuf::from("/tmp").join(format!("axlw-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("s.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A socket that records what each connection sent, until it closes.
struct Recorder {
    listener: UnixListener,
}

impl Recorder {
    fn bind(path: &Path) -> Self {
        Self {
            listener: UnixListener::bind(path).unwrap(),
        }
    }

    /// The bytes of the next connection, or `None` if nobody connects within `wait`.
    async fn next(&self, wait: Duration) -> Option<String> {
        let (mut stream, _) = tokio::time::timeout(wait, self.listener.accept())
            .await
            .ok()?
            .unwrap();
        let mut buf = String::new();
        stream.read_to_string(&mut buf).await.unwrap();
        Some(buf)
    }
}

fn write_wake(home: &Path, session: SessionId, socket: &Path, token: Option<&str>) {
    session_file::write_wake(
        &session_file::wake_path(home, PID),
        &WakeFile {
            session_id: session,
            channels: vec![ChannelRecord::ClaudeSocket {
                socket: socket.to_path_buf(),
                token: token.map(str::to_string),
            }],
        },
    )
    .unwrap();
}

fn adapter(home: &Path, session: SessionId) -> ClaudeSocketAdapter {
    ClaudeSocketAdapter::new(home.to_path_buf(), PID, session, EnvSocket::none())
}

#[tokio::test]
async fn pokes_with_auth_then_message_line() {
    let dir = Scratch::new();
    let rec = Recorder::bind(&dir.socket());
    let session = SessionId::new();
    write_wake(&dir.0, session, &dir.socket(), Some("tok-123"));
    let a = adapter(&dir.0, session);
    assert_eq!(a.channel(), WakeChannel::ClaudeSocket);

    let (outcome, sent) = tokio::join!(a.poke("[axl wake] hello"), async {
        rec.next(Duration::from_secs(5)).await
    });
    assert_eq!(outcome, PokeOutcome::Sent);
    assert_eq!(
        sent.unwrap(),
        "{\"type\":\"auth\",\"token\":\"tok-123\"}\n\
         {\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"[axl wake] hello\"}}\n"
    );
}

#[tokio::test]
async fn no_token_sends_the_message_line_alone() {
    let dir = Scratch::new();
    let rec = Recorder::bind(&dir.socket());
    let session = SessionId::new();
    write_wake(&dir.0, session, &dir.socket(), None);
    let a = adapter(&dir.0, session);
    let (outcome, sent) = tokio::join!(a.poke("hi"), rec.next(Duration::from_secs(5)));
    assert_eq!(outcome, PokeOutcome::Sent);
    assert_eq!(
        sent.unwrap(),
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n"
    );
}

#[test]
fn a_multi_line_wake_stays_one_json_line() {
    let text = "[axl wake] line one\nNext: call \"task_claim\"";
    let lines = wire_lines(None, text);
    assert_eq!(lines.matches('\n').count(), 1, "{lines:?}");
    let v: serde_json::Value = serde_json::from_str(lines.trim_end()).unwrap();
    assert_eq!(v["message"]["content"], text);
}

#[tokio::test]
async fn check_passes_only_while_the_socket_answers() {
    let dir = Scratch::new();
    let session = SessionId::new();
    write_wake(&dir.0, session, &dir.socket(), Some("t"));
    let a = adapter(&dir.0, session);
    // No socket yet.
    assert!(!a.check().await);
    let rec = Recorder::bind(&dir.socket());
    assert!(a.check().await);
    // check() connects without sending a line.
    assert_eq!(rec.next(Duration::from_secs(5)).await.as_deref(), Some(""));
}

#[tokio::test]
async fn stale_wake_file_is_ignored() {
    let dir = Scratch::new();
    let rec = Recorder::bind(&dir.socket());
    // Left by another session that ran under the same (reused) pid.
    write_wake(&dir.0, SessionId::new(), &dir.socket(), Some("t"));
    let a = adapter(&dir.0, SessionId::new());
    assert!(!a.check().await);
    assert!(matches!(a.poke("x").await, PokeOutcome::Failed(_)));
    assert_eq!(
        rec.next(Duration::from_millis(300)).await,
        None,
        "nothing connected"
    );
}

#[tokio::test]
async fn claude_socket_gone_reports_none() {
    let dir = Scratch::new();
    let session = SessionId::new();
    write_wake(&dir.0, session, &dir.socket(), Some("t"));
    let rec = Recorder::bind(&dir.socket());
    let a = adapter(&dir.0, session);
    assert!(a.check().await);
    let _ = rec.next(Duration::from_secs(5)).await;
    // The harness exits: its socket goes away.
    drop(rec);
    std::fs::remove_file(dir.socket()).unwrap();
    assert!(!a.check().await);
    let outcome = tokio::time::timeout(Duration::from_secs(30), a.poke("x"))
        .await
        .expect("a poke to a gone socket fails at once");
    assert!(matches!(outcome, PokeOutcome::Failed(_)), "{outcome:?}");
}

#[tokio::test]
async fn failure_detail_never_holds_the_token() {
    let dir = Scratch::new();
    let session = SessionId::new();
    write_wake(&dir.0, session, &dir.socket(), Some("secret-token-9"));
    let a = adapter(&dir.0, session);
    let PokeOutcome::Failed(detail) = a.poke("x").await else {
        panic!("no socket: the poke fails");
    };
    assert!(!detail.contains("secret-token-9"), "{detail}");
    let wake = session_file::read_wake(&session_file::wake_path(&dir.0, PID)).unwrap();
    assert!(!format!("{wake:?}").contains("secret-token-9"));
}

#[tokio::test]
async fn bridge_environment_is_the_fallback() {
    let dir = Scratch::new();
    let rec = Recorder::bind(&dir.socket());
    let socket = dir.socket();
    let env = Env::from_pairs([
        ("CLAUDE_CODE_MESSAGING_SOCKET", socket.to_str().unwrap()),
        ("CLAUDE_CODE_MESSAGING_TOKEN", "env-tok"),
    ]);
    let a = ClaudeSocketAdapter::new(
        dir.0.clone(),
        PID,
        SessionId::new(),
        EnvSocket::from_env(&env),
    );
    let (outcome, sent) = tokio::join!(a.poke("hi"), rec.next(Duration::from_secs(5)));
    assert_eq!(outcome, PokeOutcome::Sent);
    assert!(
        sent.unwrap()
            .starts_with("{\"type\":\"auth\",\"token\":\"env-tok\"}\n")
    );
}

#[tokio::test]
async fn select_adapter_picks_each_harness_channel() {
    let dir = Scratch::new();
    let home = dir.0.to_str().unwrap();
    let env = Env::from_pairs([("HOME", home)]);
    let claude = Config::resolve("claude-code", &dir.0, &env);
    assert_eq!(
        select_adapter(&claude, &env, PID).channel(),
        WakeChannel::ClaudeSocket
    );
    // Codex has an app-server adapter; with no thread recorded it is not usable.
    let codex = select_adapter(&Config::resolve("codex", &dir.0, &env), &env, PID);
    assert_eq!(codex.channel(), WakeChannel::CodexAppServer);
    assert!(!codex.check().await);
    let opencode = select_adapter(&Config::resolve("opencode", &dir.0, &env), &env, PID);
    assert_eq!(opencode.channel(), WakeChannel::None);
    assert!(!opencode.check().await);
}

fn write_rewake(home: &Path, session: SessionId, armed: bool) {
    write_rewake_until(home, session, armed, Some(session_file::now_unix() + 3600));
}

fn write_rewake_until(home: &Path, session: SessionId, armed: bool, expires: Option<u64>) {
    session_file::write_private_json(
        &session_file::rewake_path(home, PID),
        &RewakeFile {
            session_id: session,
            host: "Conductor".into(),
            version: Some("2.1.329".into()),
            armed,
            reason: None,
            expires_unix: expires,
        },
    )
    .unwrap();
}

#[tokio::test]
async fn an_expired_or_undated_armed_record_falls_back_to_none() {
    let dir = Scratch::new();
    let session = SessionId::new();
    let a = claude(&dir.0, session);
    write_rewake_until(&dir.0, session, true, Some(session_file::now_unix() - 1));
    assert!(!ClaudeRewake::new(dir.0.clone(), PID, session).armed());
    assert!(!a.check().await);
    assert_eq!(a.channel(), WakeChannel::None);
    write_rewake_until(&dir.0, session, true, None);
    assert!(!a.check().await, "no expiry: fail closed");
    assert_eq!(a.channel(), WakeChannel::None);
}

fn claude(home: &Path, session: SessionId) -> ClaudeAdapter {
    ClaudeAdapter::new(
        adapter(home, session),
        ClaudeRewake::new(home.to_path_buf(), PID, session),
    )
}

#[tokio::test]
async fn sdk_rewake_is_the_channel_when_no_socket_answers() {
    let dir = Scratch::new();
    let session = SessionId::new();
    let a = claude(&dir.0, session);
    // Nothing armed, no socket: pull.
    assert!(!a.check().await);
    assert_eq!(a.channel(), WakeChannel::None);
    // A rewake file that says not armed (version gate failed) still means pull.
    write_rewake(&dir.0, session, false);
    assert!(!a.check().await);
    assert_eq!(a.channel(), WakeChannel::None);
    write_rewake(&dir.0, session, true);
    assert!(a.check().await);
    assert_eq!(a.channel(), WakeChannel::ClaudeMonitor);
}

/// The listener's `closed` arm: an open rewake channel closes once its record stops being
/// armed, so the bridge drops `claude-monitor` without waiting for its next round; the
/// reason then says why.
#[tokio::test]
async fn an_open_rewake_channel_closes_when_the_waiter_is_disarmed() {
    let dir = Scratch::new();
    let session = SessionId::new();
    let a = claude(&dir.0, session);
    write_rewake(&dir.0, session, true);
    assert!(a.check().await);
    assert_eq!(a.reason(), None, "armed: no reason");
    // Still armed: `closed` does not resolve.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), a.closed())
            .await
            .is_err()
    );
    // The waiter times out and marks the record off.
    session_file::write_private_json(
        &session_file::rewake_path(&dir.0, PID),
        &RewakeFile {
            session_id: session,
            host: "T3 Code".into(),
            version: Some("2.1.329".into()),
            armed: false,
            reason: Some("the rewake waiter timed out; the next stop arms a new one".into()),
            expires_unix: None,
        },
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), a.closed())
        .await
        .expect("closes once disarmed");
    assert!(!a.check().await);
    assert_eq!(a.channel(), WakeChannel::None);
    assert_eq!(
        a.reason().as_deref(),
        Some(
            "asyncRewake off in T3 Code: the rewake waiter timed out; the next stop arms a new one"
        )
    );
}

#[tokio::test]
async fn a_terminal_session_gives_no_rewake_reason() {
    let dir = Scratch::new();
    let a = claude(&dir.0, SessionId::new());
    assert!(!a.check().await);
    assert_eq!(a.reason(), None);
}

#[tokio::test]
async fn the_socket_wins_over_an_armed_rewake() {
    let dir = Scratch::new();
    let rec = Recorder::bind(&dir.socket());
    let session = SessionId::new();
    write_wake(&dir.0, session, &dir.socket(), None);
    write_rewake(&dir.0, session, true);
    let a = claude(&dir.0, session);
    assert!(a.check().await);
    assert_eq!(a.channel(), WakeChannel::ClaudeSocket);
    let _ = rec.next(Duration::from_secs(5)).await;
    let (outcome, sent) = tokio::join!(a.poke("hi"), rec.next(Duration::from_secs(5)));
    assert_eq!(outcome, PokeOutcome::Sent);
    assert!(sent.unwrap().contains("\"content\":\"hi\""));
    assert!(
        !session_file::rewake_wake_path(&dir.0, PID).exists(),
        "no handoff when the socket took it"
    );
}

#[tokio::test]
async fn another_sessions_rewake_file_is_ignored() {
    let dir = Scratch::new();
    write_rewake(&dir.0, SessionId::new(), true);
    let a = claude(&dir.0, SessionId::new());
    assert!(!a.check().await);
    assert_eq!(a.channel(), WakeChannel::None);
}

#[tokio::test]
async fn rewake_poke_is_sent_once_the_waiter_takes_it() {
    let dir = Scratch::new();
    let session = SessionId::new();
    write_rewake(&dir.0, session, true);
    let a = claude(&dir.0, session);
    assert!(a.check().await);
    let path = session_file::rewake_wake_path(&dir.0, PID);
    let waiter = async {
        // The waiter polls for the handoff and takes it.
        for _ in 0..50 {
            if let Some(w) = session_file::take_handoff(&path, session) {
                return Some(w.text);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    };
    let (outcome, taken) = tokio::join!(a.poke("[axl wake] go"), waiter);
    assert_eq!(outcome, PokeOutcome::Sent);
    assert_eq!(taken.as_deref(), Some("[axl wake] go"));
}

/// `held` ends the attempt on the server (the reservation is cleared), so the handoff is
/// withdrawn with it: nothing is left for a later stop's waiter to deliver.
#[tokio::test]
async fn rewake_poke_with_no_waiter_is_held_and_withdrawn() {
    let dir = Scratch::new();
    let session = SessionId::new();
    write_rewake(&dir.0, session, true);
    let a = claude(&dir.0, session);
    assert!(a.check().await);
    let outcome = a.poke("[axl wake] later").await;
    assert!(matches!(outcome, PokeOutcome::Held(_)), "{outcome:?}");
    let path = session_file::rewake_wake_path(&dir.0, PID);
    assert!(!path.exists(), "withdrawn");
    assert_eq!(session_file::take_handoff(&path, session), None);
}

#[test]
fn a_handoff_is_taken_only_by_its_own_session() {
    let dir = Scratch::new();
    let session = SessionId::new();
    let path = session_file::rewake_wake_path(&dir.0, PID);
    session_file::write_private_json(
        &path,
        &session_file::HandoffWake {
            session_id: session,
            text: "x".into(),
        },
    )
    .unwrap();
    assert_eq!(session_file::take_handoff(&path, SessionId::new()), None);
    assert!(path.exists(), "another session's taker leaves it");
    assert_eq!(
        session_file::take_handoff(&path, session).map(|w| w.text),
        Some("x".into())
    );
    assert!(!path.exists());
}
