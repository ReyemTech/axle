//! The `wake.json` union (harness adapters design, "`wake.json`: one file, a union of
//! channels"), the steer rule and the `axl codex` argv. The receiver lease is tested
//! against the store in `store_receiver.rs`.

use axle::bridge::session_file::{self, ChannelRecord, CodexVia, WakeFile};
use axle::cli::codex::launch_plan;
use axle::domain::{SessionId, WakeTrigger};
use axle::service::wake::steer_ok;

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
    for t in [
        WakeTrigger::ReviewActivity,
        WakeTrigger::CiFailing,
        WakeTrigger::BlockedClean,
    ] {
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

fn argv(args: &[&str]) -> axle::cli::codex::LaunchPlan {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    launch_plan(&args, "ws://127.0.0.1:4100", "prompt")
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
    // A plain start opens with the Axle prompt.
    assert_eq!(p.tui, ["--remote", "ws://127.0.0.1:4100", "prompt"]);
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

/// A fresh temp dir standing in for `$HOME` (never the real `~/.axl`).
struct TempHome(std::path::PathBuf);

impl TempHome {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-sweep-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(p.join(".axl").join("sessions").join("usage")).unwrap();
        Self(p)
    }

    fn sessions(&self) -> std::path::PathBuf {
        self.0.join(".axl").join("sessions")
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.sessions().join(name), "x").unwrap();
    }

    fn names(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.sessions())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        out.sort();
        out
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// `<pid>.*` files outlived their harness: a sweep removes those of dead pids only.
#[test]
fn sweep_removes_only_dead_pids_files() {
    let home = TempHome::new();
    for name in [
        "100.json",
        "100.turn",
        "100.pane.json",
        "100.0190-a.wake.json",
        "200.json",
        "200.seen",
        "300.limits",
        ".200.json.1.tmp",
        "notes.txt",
        "12x.json",
    ] {
        home.touch(name);
    }
    // A directory named like a pid is never removed.
    std::fs::create_dir(home.sessions().join("100.d")).unwrap();
    let removed = session_file::sweep_dead_with(&home.0, |pid| pid == 200);
    assert_eq!(removed, 5);
    assert_eq!(
        home.names(),
        [
            ".200.json.1.tmp",
            "100.d",
            "12x.json",
            "200.json",
            "200.seen",
            "notes.txt",
            "usage",
        ]
    );
}

#[test]
fn sweep_keeps_this_process_and_tolerates_no_dir() {
    let home = TempHome::new();
    let me = std::process::id();
    home.touch(&format!("{me}.json"));
    assert_eq!(session_file::sweep_dead(&home.0), 0);
    assert_eq!(home.names(), [format!("{me}.json"), "usage".into()]);
    let empty = std::env::temp_dir().join(format!("axl-sweep-none-{}", uuid::Uuid::now_v7()));
    assert_eq!(session_file::sweep_dead(&empty), 0);
}

// `axl statusline`'s context files are named for a Claude session, not a pid: a sweep removes
// them once they are a day old, whatever process is alive.
#[test]
fn sweep_removes_day_old_context_files() {
    let home = TempHome::new();
    home.touch("0190-fresh.ctx.json");
    home.touch("0190-old.ctx.json");
    let old = std::fs::File::options()
        .write(true)
        .open(home.sessions().join("0190-old.ctx.json"))
        .unwrap();
    old.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 3600))
        .unwrap();
    drop(old);
    assert_eq!(session_file::sweep_dead_with(&home.0, |_| true), 1);
    assert_eq!(home.names(), ["0190-fresh.ctx.json", "usage"]);
}
