//! The `wake.json` union (harness adapters design, "`wake.json`: one file, a union of
//! channels"), the steer rule, the in-memory receiver lease and the `axl codex` argv.

use axle::bridge::session_file::{self, ChannelRecord, CodexVia, WakeFile};
use axle::cli::codex::launch_plan;
use axle::domain::{SessionId, WakeTrigger};
use axle::service::receiver::{ClaimReceiver, MemoryLeases, ReceiverClaim, ReceiverLeases};
use axle::service::wake::steer_ok;
use time::macros::datetime;

#[test]
fn wake_file_reads_legacy_claude_shape() {
    let s = SessionId::new();
    let legacy = format!(r#"{{"session_id":"{s}","socket":"/tmp/x.sock","token":"t"}}"#);
    let w: WakeFile = serde_json::from_str(&legacy).unwrap();
    assert_eq!(w.session_id, s);
    let (socket, token) = w.claude_socket().unwrap();
    assert_eq!(socket, std::path::Path::new("/tmp/x.sock"));
    assert_eq!(token, Some("t"));
}

#[test]
fn wake_file_union_round_trip() {
    let mut w = WakeFile::new(SessionId::new());
    w.put(ChannelRecord::ClaudeSocket {
        socket: "/tmp/a.sock".into(),
        token: Some("secret".into()),
    });
    w.put(ChannelRecord::CodexAppServer {
        thread_id: "th".into(),
        via: CodexVia::Proxy {},
        host: None,
    });
    w.put(ChannelRecord::CodexAppServer {
        thread_id: "th2".into(),
        via: CodexVia::Url("ws://127.0.0.1:1".into()),
        host: None,
    });
    let text = serde_json::to_string(&w).unwrap();
    assert!(text.contains(r#""kind":"codex-app-server""#), "{text}");
    assert!(
        text.contains(r#""via":{"url":"ws://127.0.0.1:1"}"#),
        "{text}"
    );
    let back: WakeFile = serde_json::from_str(&text).unwrap();
    assert_eq!(back, w);
    assert_eq!(
        back.channels.len(),
        2,
        "put replaces a record of the same kind"
    );
    assert!(
        !format!("{w:?}").contains("secret"),
        "Debug redacts the token"
    );
    // A proxy record is written as the spec shows it.
    let proxy = serde_json::to_value(CodexVia::Proxy {}).unwrap();
    assert_eq!(proxy, serde_json::json!({"proxy": {}}));
}

#[test]
fn wake_file_skips_unknown_kinds() {
    let s = SessionId::new();
    let text = format!(
        r#"{{"session_id":"{s}","channels":[{{"kind":"copilot-ui","address":"x"}},{{"kind":"claude-socket","socket":"/s"}}]}}"#
    );
    let w: WakeFile = serde_json::from_str(&text).unwrap();
    assert_eq!(w.channels.len(), 1);
}

#[test]
fn wake_file_ignores_other_session_on_write() {
    // `session_wake_path` names the session, so two bridges under one daemon pid never
    // share a file.
    let home = std::path::Path::new("/h");
    let (a, b) = (SessionId::new(), SessionId::new());
    assert_ne!(
        session_file::session_wake_path(home, 7, a),
        session_file::session_wake_path(home, 7, b)
    );
}

#[test]
fn steer_ok_for_human_mail() {
    for t in [
        WakeTrigger::HumanPost,
        WakeTrigger::HumanReply,
        WakeTrigger::HumanDecision,
    ] {
        assert!(steer_ok(t, false) && steer_ok(t, true), "{t:?}");
    }
}

#[test]
fn steer_ok_for_review_on_owned_task() {
    for t in [WakeTrigger::ReviewActivity, WakeTrigger::CiFailing] {
        assert!(steer_ok(t, true), "{t:?}");
        assert!(!steer_ok(t, false), "{t:?} on a task it does not own");
    }
}

#[test]
fn steer_refused_for_peer_mail() {
    for t in [
        WakeTrigger::PeerPost,
        WakeTrigger::ChildClosed,
        WakeTrigger::Queue,
        WakeTrigger::AutoStart,
        WakeTrigger::StartNow,
        WakeTrigger::RequestApproved,
        WakeTrigger::ChildOfSanctioned,
    ] {
        assert!(!steer_ok(t, true), "{t:?}");
    }
}

const T0: time::OffsetDateTime = datetime!(2026-11-30 12:00 UTC);

fn claim(session: SessionId, receiver: &str, secs: i64, replace: bool) -> ClaimReceiver {
    ClaimReceiver {
        session,
        receiver: receiver.into(),
        until: T0 + time::Duration::seconds(secs),
        replace,
    }
}

#[test]
fn memory_lease_one_winner() {
    let leases = std::sync::Arc::new(MemoryLeases::new());
    let s = SessionId::new();
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let leases = leases.clone();
            std::thread::spawn(move || leases.claim(claim(s, &format!("w{i}"), 30, false), T0))
        })
        .collect();
    let won = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|c| matches!(c, ReceiverClaim::Held { .. }))
        .count();
    assert_eq!(won, 1);
    assert!(leases.live(s, T0));
}

#[test]
fn memory_lease_renew_by_holder_only() {
    let leases = MemoryLeases::new();
    let s = SessionId::new();
    leases.claim(claim(s, "a", 30, false), T0);
    assert!(leases.renew(s, "a", T0 + time::Duration::seconds(60)));
    assert!(!leases.renew(s, "b", T0 + time::Duration::seconds(60)));
    // The holder re-claiming is a renewal.
    assert!(matches!(
        leases.claim(claim(s, "a", 90, false), T0),
        ReceiverClaim::Held { .. }
    ));
}

#[test]
fn memory_lease_takeover_with_replace() {
    let leases = MemoryLeases::new();
    let s = SessionId::new();
    leases.claim(claim(s, "old", 30, false), T0);
    assert!(matches!(
        leases.claim(claim(s, "new", 30, false), T0),
        ReceiverClaim::Taken { .. }
    ));
    assert!(matches!(
        leases.claim(claim(s, "new", 30, true), T0),
        ReceiverClaim::Held { .. }
    ));
    assert!(!leases.renew(s, "old", T0 + time::Duration::seconds(40)));
}

#[test]
fn memory_lease_expires() {
    let leases = MemoryLeases::new();
    let s = SessionId::new();
    leases.claim(claim(s, "a", 30, false), T0);
    let later = T0 + time::Duration::seconds(31);
    assert!(!leases.live(s, later));
    assert!(matches!(
        leases.claim(claim(s, "b", 60, false), later),
        ReceiverClaim::Held { .. }
    ));
}

#[test]
fn memory_lease_empty_after_restart() {
    // A new table (a restarted server) holds nothing: live watchers re-claim.
    let s = SessionId::new();
    MemoryLeases::new().claim(claim(s, "a", 30, false), T0);
    assert!(!MemoryLeases::new().live(s, T0));
}

fn argv(args: &[&str]) -> axle::cli::codex::LaunchPlan {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    launch_plan(&args, "ws://127.0.0.1:4100")
}

#[test]
fn codex_launcher_forwards_only_config_flags() {
    let p = argv(&[
        "--profile",
        "work",
        "-c",
        "model=\"o3\"",
        "--config=a.b=1",
        "-cx=2",
        "resume",
        "--last",
    ]);
    assert_eq!(
        p.server,
        [
            "app-server",
            "--listen",
            "ws://127.0.0.1:4100",
            "-c",
            "model=\"o3\"",
            "-c",
            "a.b=1",
            "-c",
            "x=2",
        ]
    );
    assert_eq!(
        p.tui,
        [
            "--remote",
            "ws://127.0.0.1:4100",
            "--profile",
            "work",
            "-c",
            "model=\"o3\"",
            "--config=a.b=1",
            "-cx=2",
            "resume",
            "--last",
        ]
    );
}

#[test]
fn codex_launcher_without_args_runs_the_tui_remote() {
    let p = argv(&[]);
    assert_eq!(p.server, ["app-server", "--listen", "ws://127.0.0.1:4100"]);
    assert_eq!(p.tui, ["--remote", "ws://127.0.0.1:4100"]);
}

#[test]
fn codex_refuses_under_conductor_and_t3() {
    use axle::bridge::embedding::{EmbeddingHost, embedding_host};
    assert_eq!(
        embedding_host([("CONDUCTOR_SESSION_ID", "x")]),
        Some(EmbeddingHost::Conductor)
    );
    assert_eq!(
        embedding_host([("T3CODE_HOME", "x")]),
        Some(EmbeddingHost::T3)
    );
    assert!(axle::cli::codex::refusal(Some(EmbeddingHost::Conductor)).is_some());
    assert!(axle::cli::codex::refusal(Some(EmbeddingHost::T3)).is_some());
}
