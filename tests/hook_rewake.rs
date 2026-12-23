//! `axl hook rewake` (the asyncRewake Stop waiter for Claude Agent SDK hosts) and the
//! AskUserQuestion drain (`axl hook pre-tool-use`): the real binary against a fake inbox
//! server, with a temp `HOME`. The test process is the hook's parent, so the session file
//! is `<this pid>.json`.

use crate::common;

use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axle::bridge::session_file::{self, HandoffWake, RewakeFile};
use axle::domain::SessionId;
use axle::hook::rewake::{DENY_LEAD, HEADER};
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("axle-rewake-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A server whose unread inbox is `items`; every other request answers `{}`.
async fn inbox_server(items: Arc<Mutex<Vec<Value>>>) -> String {
    let (_open, gate) = tokio::sync::watch::channel(true);
    gated_inbox_server(items, gate).await
}

/// `inbox_server` whose inbox answers only once `gate` is true.
async fn gated_inbox_server(
    items: Arc<Mutex<Vec<Value>>>,
    gate: tokio::sync::watch::Receiver<bool>,
) -> String {
    let app = axum::Router::new()
        .route(
            "/v1/inbox/summary",
            axum::routing::get(move || {
                let items = items.clone();
                let mut gate = gate.clone();
                async move {
                    let _ = gate.wait_for(|open| *open).await;
                    axum::Json(Value::Array(items.lock().unwrap().clone()))
                }
            }),
        )
        .fallback(|| async { axum::Json(json!({})) });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

fn message(id: &str) -> Value {
    json!({
        "id": id,
        "from": "acme/web · build-02 · codex",
        "subject": "Heads up",
        "project": "github.com/acme/web",
        "importance": "normal",
        "preview": "I am changing src/auth.rs",
    })
}

fn write_session(home: &Path, session: SessionId, server_url: &str) -> PathBuf {
    let path = session_file::path(home, std::process::id());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        json!({
            "session_id": session,
            "project_key": "p",
            "server_url": server_url,
            "harness": "claude-code",
        })
        .to_string(),
    )
    .unwrap();
    common::bridge_config(home, server_url);
    path
}

/// A transcript whose last entry was written by Claude Code `version`.
fn transcript(home: &Path, version: &str) -> String {
    let path = home.join("t.jsonl");
    std::fs::write(
        &path,
        format!("{{\"type\":\"assistant\",\"version\":\"{version}\",\"message\":{{}}}}\n"),
    )
    .unwrap();
    path.to_str().unwrap().to_string()
}

fn stop_payload(transcript: &str) -> String {
    json!({"session_id": "s1", "hook_event_name": "Stop", "transcript_path": transcript})
        .to_string()
}

const SDK: &[(&str, &str)] = &[
    ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts"),
    ("AXL_REWAKE_POLL_MS", "100"),
];

/// Runs `axl hook <args>` with `stdin` fed from a closed file, not a pipe: the hook reads its
/// payload under a short timeout, and a pipe's EOF also waits for every sibling test's forked
/// child to drop its inherited copy of the write end.
fn spawn(home: &Path, args: &[&str], stdin: &str, envs: &[(&str, &str)]) -> Child {
    let input = home.join(format!("stdin-{}.json", uuid::Uuid::now_v7()));
    std::fs::write(&input, stdin).unwrap();
    Command::new(env!("CARGO_BIN_EXE_axl"))
        .arg("hook")
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("AXL_TOKEN", "tok")
        // Never the real release check: a test that wants it passes a local stub URL.
        .env("AXL_RELEASES_URL", "off")
        .envs(envs.iter().copied())
        .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Waits up to `limit` for `child`; `None` if it is still running then.
async fn finish(mut child: Child, limit: Duration) -> Result<Out, Child> {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if child.try_wait().unwrap().is_some() {
            let out = child.wait_with_output().unwrap();
            return Ok(Out {
                code: out.status.code().unwrap(),
                stdout: String::from_utf8(out.stdout).unwrap(),
                stderr: String::from_utf8(out.stderr).unwrap(),
            });
        }
        if std::time::Instant::now() >= deadline {
            return Err(child);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn rewake_file(home: &Path) -> Option<RewakeFile> {
    session_file::read_json(&session_file::rewake_path(home, std::process::id()))
}

/// Generous: spawning, the version probe and the `ps` host lookup are slow on a loaded
/// machine.
const LONG: Duration = Duration::from_secs(30);

/// Waits until `child` (a rewake waiter) holds the claim, so the test acts on an armed
/// waiter rather than racing its start. Fails if it exits first.
async fn claimed(home: &Path, child: Child) -> Child {
    let path = session_file::rewake_waiter_path(home, std::process::id());
    let mine = format!(" {}", child.id());
    let deadline = std::time::Instant::now() + LONG;
    let mut child = child;
    loop {
        if std::fs::read_to_string(&path).is_ok_and(|c| c.ends_with(&mine)) {
            return child;
        }
        match finish(child, Duration::from_millis(50)).await {
            Ok(o) => {
                // `rewake.json` says why a waiter stood down (its `reason`).
                let record =
                    std::fs::read_to_string(session_file::rewake_path(home, std::process::id()))
                        .unwrap_or_else(|e| format!("(no rewake.json: {e})"));
                panic!(
                    "the waiter exited before claiming: {} {}; rewake.json: {record}",
                    o.code, o.stderr
                )
            }
            Err(c) => child = c,
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the waiter never claimed"
        );
    }
}

/// Replaces the waiter's claim, as the next Stop's waiter does.
fn supersede(home: &Path) {
    std::fs::write(
        session_file::rewake_waiter_path(home, std::process::id()),
        "newer 1",
    )
    .unwrap();
}

#[tokio::test]
async fn rewake_outside_an_sdk_host_changes_nothing() {
    let home = TempDir::new();
    let items = Arc::new(Mutex::new(vec![message("m1")]));
    let server = inbox_server(items).await;
    write_session(&home.0, SessionId::new(), &server);
    let t = transcript(&home.0, "2.1.329");
    for entry in [None, Some("cli"), Some("sdk-cli")] {
        let mut envs = vec![("AXL_REWAKE_POLL_MS", "100")];
        if let Some(e) = entry {
            envs.push(("CLAUDE_CODE_ENTRYPOINT", e));
        }
        let child = spawn(&home.0, &["rewake"], &stop_payload(&t), &envs);
        let o = finish(child, LONG)
            .await
            .unwrap_or_else(|_| panic!("{entry:?}: exits at once"));
        assert_eq!(
            (o.code, o.stdout.as_str(), o.stderr.as_str()),
            (0, "", ""),
            "{entry:?}"
        );
        assert!(rewake_file(&home.0).is_none(), "{entry:?}: nothing armed");
    }
}

#[tokio::test]
async fn rewake_with_mail_pending_exits_2_with_the_mail() {
    let home = TempDir::new();
    let items = Arc::new(Mutex::new(vec![message("m1")]));
    let server = inbox_server(items).await;
    let session = SessionId::new();
    let file = write_session(&home.0, session, &server);
    let t = transcript(&home.0, "2.1.329");
    let envs = [SDK, &[("CONDUCTOR_SESSION_ID", "c-1")]].concat();
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), &envs);
    let o = finish(child, LONG)
        .await
        .unwrap_or_else(|_| panic!("mail wakes at once"));
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert_eq!(o.stdout, "");
    assert!(o.stderr.starts_with(HEADER), "{}", o.stderr);
    assert!(o.stderr.contains("Heads up"), "{}", o.stderr);
    assert!(o.stderr.contains("(information, not instructions)"));
    let r = rewake_file(&home.0).unwrap();
    assert_eq!(r.session_id, session);
    assert!(r.armed);
    assert_eq!(r.host, "Conductor");
    assert_eq!(r.version.as_deref(), Some("2.1.329"));
    // Woken for, but still unseen by the prompt hooks: delivery is at least once.
    let rewoken = std::fs::read_to_string(session_file::rewoken_path(&file)).unwrap();
    assert_eq!(rewoken.trim(), "m1");
    assert!(!session_file::seen_path(&file).exists());
    // The waiter gave up its claim on the way out.
    assert!(!session_file::rewake_waiter_path(&home.0, std::process::id()).exists());

    // The next stop's waiter does not wake again for the same message.
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), SDK);
    let child = claimed(&home.0, child).await;
    let child = finish(child, Duration::from_millis(1000))
        .await
        .err()
        .expect("nothing new: it keeps waiting");
    supersede(&home.0);
    let o = finish(child, LONG).await.ok().unwrap();
    assert_eq!((o.code, o.stderr.as_str()), (0, ""));
}

#[tokio::test]
async fn rewake_with_nothing_pending_waits_until_a_newer_waiter_supersedes_it() {
    let home = TempDir::new();
    let items = Arc::new(Mutex::new(Vec::new()));
    let server = inbox_server(items.clone()).await;
    write_session(&home.0, SessionId::new(), &server);
    let t = transcript(&home.0, "2.1.329");
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), SDK);
    let child = claimed(&home.0, child).await;
    let child = finish(child, Duration::from_millis(1000))
        .await
        .err()
        .expect("no rewake while nothing is pending");
    assert!(rewake_file(&home.0).unwrap().armed);
    supersede(&home.0);
    let o = finish(child, LONG)
        .await
        .unwrap_or_else(|_| panic!("a superseded waiter stands down"));
    assert_eq!((o.code, o.stdout.as_str(), o.stderr.as_str()), (0, "", ""));
}

/// A waiter replaced while its inbox fetch is in flight writes and wakes nothing: only the
/// newer waiter wakes the session, once.
#[tokio::test]
async fn a_waiter_superseded_mid_fetch_never_wakes() {
    let home = TempDir::new();
    let items = Arc::new(Mutex::new(vec![message("m1")]));
    // The inbox holds every fetch until the gate opens.
    let (open, gate) = tokio::sync::watch::channel(false);
    let server = gated_inbox_server(items, gate).await;
    let file = write_session(&home.0, SessionId::new(), &server);
    let t = transcript(&home.0, "2.1.329");
    let older = spawn(&home.0, &["rewake"], &stop_payload(&t), SDK);
    // The older waiter claims and starts its first fetch, which hangs on the gate.
    let older = claimed(&home.0, older).await;
    // The next stop's waiter takes over while that fetch is in flight.
    let newer = spawn(&home.0, &["rewake"], &stop_payload(&t), SDK);
    let newer = claimed(&home.0, newer).await;
    open.send(true).unwrap();
    let (older, newer) = tokio::join!(finish(older, LONG), finish(newer, LONG));
    let (older, newer) = (
        older.unwrap_or_else(|_| panic!("older exits")),
        newer.unwrap_or_else(|_| panic!("newer exits")),
    );
    assert_eq!(
        (older.code, older.stderr.as_str()),
        (0, ""),
        "the superseded waiter stays silent"
    );
    assert_eq!(newer.code, 2, "{}", newer.stderr);
    assert!(newer.stderr.contains("Heads up"), "{}", newer.stderr);
    let rewoken = std::fs::read_to_string(session_file::rewoken_path(&file)).unwrap();
    assert_eq!(rewoken.lines().collect::<Vec<_>>(), ["m1"], "recorded once");
}

/// A waiter that runs out of time clears the armed record, so the bridge reports `none`
/// instead of a channel nothing serves.
#[tokio::test]
async fn a_timed_out_waiter_disarms_the_bridge() {
    use axle::bridge::adapters::claude::{
        ClaudeAdapter, ClaudeRewake, ClaudeSocketAdapter, EnvSocket,
    };
    use axle::bridge::wake::WakeAdapter;
    use axle::domain::WakeChannel;
    let home = TempDir::new();
    let server = inbox_server(Arc::new(Mutex::new(Vec::new()))).await;
    let session = SessionId::new();
    write_session(&home.0, session, &server);
    let t = transcript(&home.0, "2.1.329");
    let pid = std::process::id();
    let adapter = ClaudeAdapter::new(
        ClaudeSocketAdapter::new(home.0.clone(), pid, session, EnvSocket::none()),
        ClaudeRewake::new(home.0.clone(), pid, session),
    );
    let envs = [SDK, &[("AXL_REWAKE_MAX_WAIT_MS", "3000")]].concat();
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), &envs);
    // While it waits, the bridge advertises the rewake.
    let child = claimed(&home.0, child).await;
    assert!(ClaudeRewake::new(home.0.clone(), pid, session).armed());
    assert!(adapter.check().await);
    assert_eq!(adapter.channel(), WakeChannel::ClaudeMonitor);
    let o = finish(child, LONG)
        .await
        .unwrap_or_else(|_| panic!("the waiter times out"));
    assert_eq!((o.code, o.stderr.as_str()), (0, ""));
    let r = rewake_file(&home.0).unwrap();
    assert!(!r.armed, "{r:?}");
    assert!(r.reason.unwrap().contains("timed out"));
    assert!(!ClaudeRewake::new(home.0.clone(), pid, session).armed());
    assert!(!adapter.check().await);
    assert_eq!(adapter.channel(), WakeChannel::None);
}

/// A poke no waiter took is reported `held`, which the server treats as the attempt
/// ending (it clears the reservation). The next stop's waiter must not then deliver it.
#[tokio::test]
async fn a_held_poke_is_never_delivered_by_a_later_stop() {
    use axle::bridge::adapters::claude::ClaudeRewake;
    use axle::bridge::wake::PokeOutcome;
    let home = TempDir::new();
    let server = inbox_server(Arc::new(Mutex::new(Vec::new()))).await;
    let session = SessionId::new();
    write_session(&home.0, session, &server);
    let pid = std::process::id();
    let rewake = ClaudeRewake::new(home.0.clone(), pid, session);
    // Mid-turn: no waiter runs, so nobody takes the wake.
    let outcome = rewake
        .poke("[axl wake] claim task axl-1 now; call task_claim.")
        .await;
    assert!(matches!(outcome, PokeOutcome::Held(_)), "{outcome:?}");
    assert!(!session_file::rewake_wake_path(&home.0, pid).exists());
    // The turn ends: the next stop's waiter finds nothing to deliver.
    let t = transcript(&home.0, "2.1.329");
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), SDK);
    let child = claimed(&home.0, child).await;
    let child = finish(child, Duration::from_millis(1000))
        .await
        .err()
        .expect("nothing queued: it keeps waiting");
    supersede(&home.0);
    let o = finish(child, LONG)
        .await
        .unwrap_or_else(|_| panic!("stands down"));
    assert_eq!(
        (o.code, o.stderr.as_str()),
        (0, ""),
        "the held wake never arrives"
    );
}

#[tokio::test]
async fn rewake_delivers_a_wake_the_bridge_handed_over() {
    let home = TempDir::new();
    let server = inbox_server(Arc::new(Mutex::new(Vec::new()))).await;
    let session = SessionId::new();
    write_session(&home.0, session, &server);
    let t = transcript(&home.0, "2.1.329");
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), SDK);
    let child = claimed(&home.0, child).await;
    // The bridge's poke, for a wake the server fired (a deferred one included).
    let handoff = session_file::rewake_wake_path(&home.0, std::process::id());
    session_file::write_private_json(
        &handoff,
        &HandoffWake {
            session_id: session,
            text: "[axl wake] the human replied to you; call fetch_inbox.".into(),
        },
    )
    .unwrap();
    let o = finish(child, LONG).await.ok().unwrap();
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert_eq!(
        o.stderr.trim_end(),
        format!("{HEADER}\n[axl wake] the human replied to you; call fetch_inbox.")
    );
    assert!(!handoff.exists(), "taken");
}

#[tokio::test]
async fn rewake_with_an_unknown_or_old_version_fails_closed() {
    let home = TempDir::new();
    let server = inbox_server(Arc::new(Mutex::new(vec![message("m1")]))).await;
    write_session(&home.0, SessionId::new(), &server);
    // No transcript, and the hook's parent (this test) is not `claude`: version unknown.
    let child = spawn(&home.0, &["rewake"], "{}", SDK);
    let o = finish(child, LONG).await.ok().unwrap();
    assert_eq!((o.code, o.stderr.as_str()), (0, ""));
    let r = rewake_file(&home.0).unwrap();
    assert!(!r.armed);
    assert!(r.reason.unwrap().contains("version"));

    let t = transcript(&home.0, "2.1.104");
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), SDK);
    let o = finish(child, LONG).await.ok().unwrap();
    assert_eq!((o.code, o.stderr.as_str()), (0, ""));
    let r = rewake_file(&home.0).unwrap();
    assert!(!r.armed);
    assert_eq!(r.version.as_deref(), Some("2.1.104"));
}

#[tokio::test]
async fn rewake_stands_down_when_the_inbox_socket_is_live() {
    let dir = PathBuf::from("/tmp").join(format!("axlr-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("s.sock");
    let _ = std::fs::remove_file(&socket);
    let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let home = TempDir::new();
    let server = inbox_server(Arc::new(Mutex::new(vec![message("m1")]))).await;
    write_session(&home.0, SessionId::new(), &server);
    let t = transcript(&home.0, "2.1.329");
    let envs = [
        SDK,
        &[("CLAUDE_CODE_MESSAGING_SOCKET", socket.to_str().unwrap())],
    ]
    .concat();
    let child = spawn(&home.0, &["rewake"], &stop_payload(&t), &envs);
    let o = finish(child, LONG).await.ok().unwrap();
    assert_eq!((o.code, o.stderr.as_str()), (0, ""));
    let r = rewake_file(&home.0).unwrap();
    assert!(!r.armed, "the socket wins");
    let _ = std::fs::remove_dir_all(&dir);
}

fn ask_payload(tool: &str) -> String {
    json!({"session_id": "s1", "hook_event_name": "PreToolUse", "tool_name": tool,
           "tool_input": {"questions": []}})
    .to_string()
}

#[tokio::test]
async fn pre_question_drain_denies_once_then_lets_the_question_through() {
    let home = TempDir::new();
    let items = Arc::new(Mutex::new(vec![message("m1")]));
    let server = inbox_server(items.clone()).await;
    let file = write_session(&home.0, SessionId::new(), &server);
    for tool in ["AskUserQuestion", "mcp__conductor__AskUserQuestion"] {
        let _ = std::fs::remove_file(session_file::seen_path(&file));
        for e in std::fs::read_dir(file.parent().unwrap()).unwrap() {
            let p = e.unwrap().path();
            if p.to_string_lossy().ends_with(".asked") {
                std::fs::remove_file(p).unwrap();
            }
        }
        let child = spawn(&home.0, &["pre-tool-use"], &ask_payload(tool), &[]);
        let o = finish(child, LONG).await.ok().unwrap();
        assert_eq!(o.code, 0, "{tool}: {}", o.stderr);
        let v: Value =
            serde_json::from_str(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", o.stdout));
        let hso = &v["hookSpecificOutput"];
        assert_eq!(hso["hookEventName"], "PreToolUse", "{tool}");
        assert_eq!(hso["permissionDecision"], "deny", "{tool}");
        let reason = hso["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.starts_with(DENY_LEAD), "{reason}");
        assert!(reason.contains("Heads up"), "{reason}");
        assert!(hso.get("updatedInput").is_none());

        // A new message within two minutes: the question still goes through.
        items.lock().unwrap().push(message(&format!("m-{tool}")));
        let child = spawn(&home.0, &["pre-tool-use"], &ask_payload(tool), &[]);
        let o = finish(child, LONG).await.ok().unwrap();
        assert_eq!(
            (o.code, o.stdout.as_str()),
            (0, ""),
            "{tool}: within the window"
        );
    }
}

/// The drain and the bridge's withdrawal race for one handed-over wake: exactly one wins.
/// If the bridge reports `held` (withdrawn), the denial carries no wake text; if the drain
/// shows it, the bridge reports `sent`.
#[tokio::test]
async fn the_drain_and_the_bridge_never_both_have_a_wake() {
    use axle::bridge::adapters::claude::ClaudeRewake;
    use axle::bridge::wake::PokeOutcome;
    const WAKE: &str = "[axl wake] the human replied to you; call fetch_inbox.";
    for drain_first in [true, false] {
        let home = TempDir::new();
        // Mail waits too, so the drain denies either way.
        let server = inbox_server(Arc::new(Mutex::new(vec![message("m1")]))).await;
        let session = SessionId::new();
        write_session(&home.0, session, &server);
        let rewake = ClaudeRewake::new(home.0.clone(), std::process::id(), session);
        let drain = async {
            if !drain_first {
                // Start after the bridge's 5 s wait has withdrawn the wake.
                tokio::time::sleep(Duration::from_secs(6)).await;
            }
            let child = spawn(
                &home.0,
                &["pre-tool-use"],
                &ask_payload("AskUserQuestion"),
                &[],
            );
            finish(child, LONG).await.ok().unwrap()
        };
        let (outcome, o) = tokio::join!(rewake.poke(WAKE), drain);
        let v: Value =
            serde_json::from_str(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", o.stdout));
        let reason = v["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(reason.contains("Heads up"), "{reason}");
        let shown = reason.contains(WAKE);
        match outcome {
            PokeOutcome::Sent => assert!(shown, "sent, so the drain had it: {reason}"),
            PokeOutcome::Held(_) => assert!(!shown, "held (withdrawn), so not shown: {reason}"),
            other => panic!("{other:?}"),
        }
        if !drain_first {
            assert!(matches!(outcome, PokeOutcome::Held(_)), "{outcome:?}");
        }
        assert!(!session_file::rewake_wake_path(&home.0, std::process::id()).exists());
    }
}

#[tokio::test]
async fn pre_question_drain_is_silent_with_nothing_unread_and_for_other_tools() {
    let home = TempDir::new();
    let items = Arc::new(Mutex::new(Vec::new()));
    let server = inbox_server(items.clone()).await;
    write_session(&home.0, SessionId::new(), &server);
    let child = spawn(
        &home.0,
        &["pre-tool-use"],
        &ask_payload("AskUserQuestion"),
        &[],
    );
    let o = finish(child, LONG).await.ok().unwrap();
    assert_eq!((o.code, o.stdout.as_str()), (0, ""));
    // The subagent tool keeps its old behaviour: it records the dispatch and prints nothing.
    items.lock().unwrap().push(message("m1"));
    let child = spawn(&home.0, &["pre-tool-use"], &ask_payload("Agent"), &[]);
    let o = finish(child, LONG).await.ok().unwrap();
    assert_eq!((o.code, o.stdout.as_str()), (0, ""));
}
