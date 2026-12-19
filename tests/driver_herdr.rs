//! The herdr pane driver against a fake `herdr` (it records its arguments and answers from
//! files beside it), and how the bridge finds its pane. Never the real herdr.

use crate::common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use axle::bridge::drivers::herdr::Herdr;
use axle::bridge::drivers::{
    Authorize, Driver, Locator, ResetOutcome, Verify, detect, pane_path, run_reset,
};
use axle::bridge::natives::hash_native;
use axle::domain::PaneDriver;

const FAKE_HERDR: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$* | socket=$HERDR_SOCKET_PATH" >> "$d/argv.log"
case "$1 $2" in
  "pane get")
    # After the idle wait, a later answer may differ (`pane.after.json`).
    if [ -f "$d/waited" ] && [ -f "$d/pane.after.json" ]; then cat "$d/pane.after.json"; else cat "$d/pane.json"; fi
    exit 0 ;;
  "agent wait") touch "$d/waited"; exit "$(cat "$d/wait.rc" 2>/dev/null || echo 0)" ;;
  "agent prompt")
    if [ -f "$d/prompt.rc" ]; then echo "herdr: prompt failed" >&2; exit "$(cat "$d/prompt.rc")"; fi
    echo '{"id":"cli:agent:prompt","result":{"type":"agent_prompted"}}'; exit 0 ;;
esac
exit 2
"#;

/// The Claude session id in the fixture.
const CLAUDE_SESSION: &str = "11111111-2222-4333-8444-555555555555";

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-herdr-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(status: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/herdr_pane_get.txt"),
    )
    .unwrap()
    .replace(
        "\"agent_status\": \"idle\"",
        &format!("\"agent_status\": \"{status}\""),
    )
}

/// A fake herdr in `dir`, answering `pane get` with the fixture at `status`.
fn herdr(dir: &Dir, status: &str) -> Herdr {
    let bin = common::fake_bin::fake_bin(&dir.0, "herdr", FAKE_HERDR);
    std::fs::write(dir.0.join("pane.json"), fixture(status)).unwrap();
    Herdr {
        bin,
        pane: "w1:p1".into(),
        socket: Some("/tmp/herdr-test.sock".into()),
        limit: Duration::from_secs(5),
    }
}

fn argv(dir: &Dir) -> Vec<String> {
    std::fs::read_to_string(dir.0.join("argv.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn typed(dir: &Dir) -> bool {
    argv(dir).iter().any(|l| l.starts_with("agent prompt"))
}

const WAIT: Duration = Duration::from_secs(2);

/// The server still wants the reset.
struct Yes;

#[async_trait::async_trait]
impl Authorize for Yes {
    async fn still_wanted(&self) -> bool {
        true
    }
}

/// The handoff was cancelled while the driver waited.
struct Cancelled;

#[async_trait::async_trait]
impl Authorize for Cancelled {
    async fn still_wanted(&self) -> bool {
        false
    }
}

// A Codex pane starts no turn after `/clear` (its SessionStart fires with the next prompt):
// the driver submits the fixed follow-up once the cleared pane is idle. Claude Code gets
// `/clear` only (`verify_match_clears`).
#[tokio::test]
async fn codex_reset_clears_then_submits_the_follow_up() {
    use axle::service::handoff::text::{CLEAR_FOLLOW_UP, clear_follow_up};
    assert_eq!(clear_follow_up("claude-code"), None);
    let dir = Dir::new();
    let h = herdr(&dir, "idle");
    let follow_up = clear_follow_up("codex");
    assert_eq!(follow_up, Some(CLEAR_FOLLOW_UP));
    let out = run_reset(
        &h,
        Some(&hash_native(CLAUDE_SESSION)),
        WAIT,
        &Yes,
        follow_up,
    )
    .await;
    assert_eq!(out, ResetOutcome::Sent);
    let socket = " | socket=/tmp/herdr-test.sock";
    assert_eq!(
        argv(&dir),
        [
            format!("pane get w1:p1{socket}"),
            format!("agent wait w1:p1 --until idle --timeout 2000{socket}"),
            format!("pane get w1:p1{socket}"),
            format!("agent prompt w1:p1 /clear{socket}"),
            format!("agent wait w1:p1 --until idle --timeout 5000{socket}"),
            format!("agent prompt w1:p1 {CLEAR_FOLLOW_UP}{socket}"),
        ]
    );
}

// A cleared pane that does not go idle gets no follow-up; the clear still counts.
#[tokio::test]
async fn codex_follow_up_skipped_when_the_pane_stays_busy() {
    let dir = Dir::new();
    let h = herdr(&dir, "idle");
    let out = run_reset(
        &h,
        Some(&hash_native(CLAUDE_SESSION)),
        WAIT,
        &WaitOnce(dir.0.clone()),
        Some("follow"),
    )
    .await;
    assert_eq!(out, ResetOutcome::Sent);
    let prompts: Vec<_> = argv(&dir)
        .into_iter()
        .filter(|l| l.starts_with("agent prompt"))
        .collect();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(prompts[0].starts_with("agent prompt w1:p1 /clear"));
}

/// Wants the reset, and from then on makes the fake's idle wait in `.0` fail (`wait.rc`).
struct WaitOnce(PathBuf);

#[async_trait::async_trait]
impl Authorize for WaitOnce {
    async fn still_wanted(&self) -> bool {
        std::fs::write(self.0.join("wait.rc"), "1").unwrap();
        true
    }
}

#[tokio::test]
async fn verify_match_clears() {
    let dir = Dir::new();
    let h = herdr(&dir, "idle");
    let out = run_reset(&h, Some(&hash_native(CLAUDE_SESSION)), WAIT, &Yes, None).await;
    assert_eq!(out, ResetOutcome::Sent);
    let socket = " | socket=/tmp/herdr-test.sock";
    assert_eq!(
        argv(&dir),
        [
            format!("pane get w1:p1{socket}"),
            format!("agent wait w1:p1 --until idle --timeout 2000{socket}"),
            format!("pane get w1:p1{socket}"),
            format!("agent prompt w1:p1 /clear{socket}"),
        ]
    );
    assert!(argv(&dir).iter().all(|l| !l.contains("--wait")));
}

#[tokio::test]
async fn verify_mismatch_types_nothing() {
    let dir = Dir::new();
    let h = herdr(&dir, "idle");
    assert_eq!(
        h.verify(Some(&hash_native("another-session"))).await,
        Verify::Mismatch
    );
    let out = run_reset(&h, Some(&hash_native("another-session")), WAIT, &Yes, None).await;
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    // Without a session on record nothing can be verified, so nothing is typed either.
    let out = run_reset(&h, None, WAIT, &Yes, None).await;
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    assert!(!typed(&dir), "{:?}", argv(&dir));
}

#[tokio::test]
async fn blocked_pane_refused() {
    let dir = Dir::new();
    let h = herdr(&dir, "blocked");
    assert_eq!(
        h.verify(Some(&hash_native(CLAUDE_SESSION))).await,
        Verify::Blocked
    );
    let out = run_reset(&h, Some(&hash_native(CLAUDE_SESSION)), WAIT, &Yes, None).await;
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    assert!(!typed(&dir));
    assert!(argv(&dir).iter().all(|l| !l.starts_with("agent wait")));
}

#[tokio::test]
async fn waits_for_idle_before_clear() {
    let dir = Dir::new();
    let h = herdr(&dir, "working");
    std::fs::write(dir.0.join("wait.rc"), "1").unwrap();
    let out = run_reset(&h, Some(&hash_native(CLAUDE_SESSION)), WAIT, &Yes, None).await;
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    assert!(!typed(&dir));
}

#[tokio::test]
async fn herdr_missing_unavailable() {
    let dir = Dir::new();
    let h = Herdr {
        bin: dir.0.join("no-such-herdr"),
        pane: "w1:p1".into(),
        socket: None,
        limit: Duration::from_secs(5),
    };
    assert!(!h.usable().await);
    assert!(matches!(
        h.verify(Some(&hash_native(CLAUDE_SESSION))).await,
        Verify::Unavailable(_)
    ));
    let out = run_reset(&h, Some(&hash_native(CLAUDE_SESSION)), WAIT, &Yes, None).await;
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    // An unreadable answer is not a match either.
    let h = herdr(&dir, "idle");
    std::fs::write(dir.0.join("pane.json"), "not json").unwrap();
    assert!(matches!(
        h.verify(Some(&hash_native(CLAUDE_SESSION))).await,
        Verify::Unavailable(_)
    ));
}

#[tokio::test]
async fn command_failure_failed() {
    let dir = Dir::new();
    let h = herdr(&dir, "idle");
    assert!(h.usable().await);
    std::fs::write(dir.0.join("prompt.rc"), "3").unwrap();
    match run_reset(&h, Some(&hash_native(CLAUDE_SESSION)), WAIT, &Yes, None).await {
        ResetOutcome::Failed(d) => assert!(d.contains("prompt failed"), "{d}"),
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn locator_from_env() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    let herdr = Locator::from_env(&env(&[
        ("HERDR_PANE_ID", "w1:p3"),
        ("HERDR_BIN_PATH", "/opt/herdr"),
        ("HERDR_SOCKET_PATH", "/run/herdr.sock"),
        ("TMUX_PANE", "%9"),
    ]))
    .unwrap();
    assert_eq!(herdr.driver, PaneDriver::Herdr);
    assert_eq!(herdr.pane_id, "w1:p3");
    assert_eq!(herdr.bin.as_deref(), Some(Path::new("/opt/herdr")));
    assert_eq!(herdr.socket.as_deref(), Some("/run/herdr.sock"));
    let tmux = Locator::from_env(&env(&[("TMUX_PANE", "%9"), ("HERDR_PANE_ID", " ")])).unwrap();
    assert_eq!(tmux.driver, PaneDriver::Tmux);
    assert_eq!(tmux.pane_id, "%9");
    assert!(Locator::from_env(&env(&[])).is_none());
}

// tmux started inside a herdr pane inherits `HERDR_PANE_ID`; the harness runs in the tmux
// pane, so the innermost multiplexer (tmux) wins, on the server `$TMUX` names.
#[test]
fn locator_prefers_tmux_nested_in_herdr() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    let nested = Locator::from_env(&env(&[
        ("HERDR_PANE_ID", "w1:p3"),
        ("HERDR_SOCKET_PATH", "/run/herdr.sock"),
        ("TMUX", "/private/tmp/tmux-501/work,4242,0"),
        ("TMUX_PANE", "%9"),
    ]))
    .unwrap();
    assert_eq!(nested.driver, PaneDriver::Tmux);
    assert_eq!(nested.pane_id, "%9");
    assert_eq!(nested.socket.as_deref(), Some("/private/tmp/tmux-501/work"));
    assert_eq!(nested.bin, None);
    // A plain tmux client keeps its socket too.
    let plain = Locator::from_env(&env(&[
        ("TMUX", "/tmp/tmux-501/default,77,1"),
        ("TMUX_PANE", "%2"),
    ]))
    .unwrap();
    assert_eq!(plain.driver, PaneDriver::Tmux);
    assert_eq!(plain.socket.as_deref(), Some("/tmp/tmux-501/default"));
}

#[test]
fn tmux_socket_from_env_value() {
    use axle::bridge::drivers::tmux_socket;
    assert_eq!(
        tmux_socket("/tmp/tmux-501/default,1234,0").as_deref(),
        Some("/tmp/tmux-501/default")
    );
    // Commas inside the path survive: only the last two fields are split off.
    assert_eq!(
        tmux_socket("/tmp/a,b/sock,1234,3").as_deref(),
        Some("/tmp/a,b/sock")
    );
    assert_eq!(tmux_socket("garbage"), None);
    assert_eq!(tmux_socket(",1,2"), None);
    assert_eq!(tmux_socket(""), None);
}

#[test]
fn detect_prefers_the_hooks_pane_file() {
    let dir = Dir::new();
    let none = |_: &str| None;
    assert!(detect(Some(&dir.0), 4242, &none).is_none());
    let from_env = |k: &str| (k == "TMUX_PANE").then(|| "%9".to_string());
    let d = detect(Some(&dir.0), 4242, &from_env).unwrap();
    assert_eq!((d.kind(), d.pane()), (PaneDriver::Tmux, "%9"));
    axle::bridge::session_file::write_private_json(
        &pane_path(&dir.0, 4242),
        &Locator {
            driver: PaneDriver::Herdr,
            pane_id: "w2:p1".into(),
            bin: None,
            socket: None,
        },
    )
    .unwrap();
    let d = detect(Some(&dir.0), 4242, &from_env).unwrap();
    assert_eq!((d.kind(), d.pane()), (PaneDriver::Herdr, "w2:p1"));
}

#[tokio::test]
async fn cancelled_before_clear_types_nothing() {
    let dir = Dir::new();
    let h = herdr(&dir, "idle");
    let out = run_reset(
        &h,
        Some(&hash_native(CLAUDE_SESSION)),
        WAIT,
        &Cancelled,
        None,
    )
    .await;
    match out {
        ResetOutcome::Refused(d) => assert!(d.contains("no longer wanted"), "{d}"),
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(!typed(&dir), "{:?}", argv(&dir));
}

#[tokio::test]
async fn stalled_command_times_out() {
    let dir = Dir::new();
    let bin = common::fake_bin::fake_bin(&dir.0, "herdr", "#!/bin/sh\nexec sleep 5\n");
    let h = Herdr {
        bin,
        pane: "w1:p1".into(),
        socket: None,
        limit: Duration::from_millis(300),
    };
    let started = std::time::Instant::now();
    match h.verify(Some(&hash_native(CLAUDE_SESSION))).await {
        Verify::Unavailable(why) => assert!(why.contains("did not finish"), "{why}"),
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert!(!h.wait_idle(Duration::from_millis(200)).await);
    assert!(matches!(h.clear().await, ResetOutcome::Failed(_)));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn busy_again_after_the_wait_types_nothing() {
    // A turn started between the idle wait and the last check: the pane still holds the
    // session but is working, so nothing is typed.
    let dir = Dir::new();
    let h = herdr(&dir, "working");
    std::fs::write(dir.0.join("pane.after.json"), fixture("working")).unwrap();
    let out = run_reset(&h, Some(&hash_native(CLAUDE_SESSION)), WAIT, &Yes, None).await;
    match out {
        ResetOutcome::Refused(d) => assert!(d.contains("not idle"), "{d}"),
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(!typed(&dir), "{:?}", argv(&dir));
}
