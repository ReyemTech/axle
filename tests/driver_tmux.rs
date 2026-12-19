//! The tmux pane driver (opt-in, unverified) against a fake `tmux`. Never the real tmux.

use crate::common;

use std::path::PathBuf;
use std::time::Duration;

use axle::bridge::drivers::tmux::Tmux;
use axle::bridge::drivers::{Authorize, ResetOutcome, run_reset};
use axle::bridge::session_file::write_turn;
use axle::domain::TurnState;

const FAKE_TMUX: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >> "$d/argv.log"
if [ "$1" = "-S" ]; then shift 2; fi
case "$1" in
  display-message) cat "$d/pane_pid"; exit 0 ;;
  send-keys) exit 0 ;;
esac
exit 2
"#;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-tmux-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fake tmux whose pane process is `pane_pid`, for a harness that is this test process,
/// with its turn file `state`, written 10 seconds ago.
fn tmux(dir: &Dir, pane_pid: u32, state: TurnState) -> Tmux {
    let bin = common::fake_bin::fake_bin(&dir.0, "tmux", FAKE_TMUX);
    std::fs::write(dir.0.join("pane_pid"), format!("{pane_pid}\n")).unwrap();
    let turn = dir.0.join("1.turn");
    write_turn(
        &turn,
        state,
        time::OffsetDateTime::now_utc() - time::Duration::seconds(10),
    )
    .unwrap();
    Tmux {
        bin,
        pane: "%3".into(),
        socket: None,
        harness_pid: std::process::id(),
        turn_file: Some(turn),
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

const WAIT: Duration = Duration::from_millis(600);

struct Yes;

#[async_trait::async_trait]
impl Authorize for Yes {
    async fn still_wanted(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn tmux_own_pane_clears() {
    let dir = Dir::new();
    // The pane's process is an ancestor of the harness (this test's parent).
    let t = tmux(&dir, std::os::unix::process::parent_id(), TurnState::Idle);
    assert_eq!(
        run_reset(&t, None, WAIT, &Yes, None).await,
        ResetOutcome::Sent
    );
    assert_eq!(
        argv(&dir),
        [
            "display-message -p -t %3 #{pane_pid}",
            "display-message -p -t %3 #{pane_pid}",
            "send-keys -t %3 -l /clear",
            "send-keys -t %3 Enter",
        ]
    );
}

// A Codex pane also gets the fixed follow-up prompt after `/clear` (its SessionStart fires
// only with the next prompt); Claude Code gets `/clear` only (`tmux_own_pane_clears`).
#[tokio::test]
async fn tmux_codex_reset_clears_then_submits_the_follow_up() {
    use axle::service::handoff::text::{CLEAR_FOLLOW_UP, clear_follow_up};
    let dir = Dir::new();
    let t = tmux(&dir, std::os::unix::process::parent_id(), TurnState::Idle);
    let out = run_reset(&t, None, WAIT, &Yes, clear_follow_up("codex")).await;
    assert_eq!(out, ResetOutcome::Sent);
    assert_eq!(
        argv(&dir),
        [
            "display-message -p -t %3 #{pane_pid}".to_string(),
            "display-message -p -t %3 #{pane_pid}".to_string(),
            "send-keys -t %3 -l /clear".to_string(),
            "send-keys -t %3 Enter".to_string(),
            format!("send-keys -t %3 -l {CLEAR_FOLLOW_UP}"),
            "send-keys -t %3 Enter".to_string(),
        ]
    );
}

// A pane on a named server (`tmux -L work`) is only reachable on that server.
#[tokio::test]
async fn tmux_on_a_named_socket_addresses_that_server() {
    let dir = Dir::new();
    let t = Tmux {
        socket: Some("/tmp/tmux-501/work".into()),
        ..tmux(&dir, std::os::unix::process::parent_id(), TurnState::Idle)
    };
    assert_eq!(
        run_reset(&t, None, WAIT, &Yes, None).await,
        ResetOutcome::Sent
    );
    assert_eq!(
        argv(&dir),
        [
            "-S /tmp/tmux-501/work display-message -p -t %3 #{pane_pid}",
            "-S /tmp/tmux-501/work display-message -p -t %3 #{pane_pid}",
            "-S /tmp/tmux-501/work send-keys -t %3 -l /clear",
            "-S /tmp/tmux-501/work send-keys -t %3 Enter",
        ]
    );
}

#[tokio::test]
async fn tmux_foreign_pane_refused() {
    let dir = Dir::new();
    // A process that is not an ancestor of the harness (one this test starts and stops).
    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let t = tmux(&dir, other.id(), TurnState::Idle);
    let out = run_reset(&t, None, WAIT, &Yes, None).await;
    let _ = other.kill();
    let _ = other.wait();
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    // pid 1 is everyone's ancestor: never taken as a match.
    let t = tmux(&dir, 1, TurnState::Idle);
    assert!(matches!(
        run_reset(&t, None, WAIT, &Yes, None).await,
        ResetOutcome::Refused(_)
    ));
    assert!(
        argv(&dir).iter().all(|l| !l.starts_with("send-keys")),
        "{:?}",
        argv(&dir)
    );
}

#[tokio::test]
async fn tmux_busy_turn_waits() {
    let dir = Dir::new();
    let t = tmux(&dir, std::os::unix::process::parent_id(), TurnState::Busy);
    let out = run_reset(&t, None, WAIT, &Yes, None).await;
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    assert!(argv(&dir).iter().all(|l| !l.starts_with("send-keys")));
}

#[tokio::test]
async fn tmux_busy_after_the_wait_types_nothing() {
    // The turn file says busy by the last check, though it was idle for the wait: the fake
    // tmux rewrites it on its second `display-message`.
    let dir = Dir::new();
    let t = tmux(&dir, std::os::unix::process::parent_id(), TurnState::Idle);
    let busy_after = format!(
        "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/argv.log\"\ncase \"$1\" in\n  display-message)\n    n=$(grep -c display-message \"$d/argv.log\")\n    if [ \"$n\" -ge 2 ]; then printf 'busy %s\\n' \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\" > \"{}\"; fi\n    cat \"$d/pane_pid\"; exit 0 ;;\n  send-keys) exit 0 ;;\nesac\nexit 2\n",
        t.turn_file.as_ref().unwrap().display()
    );
    let bin = common::fake_bin::fake_bin(&dir.0, "tmux", &busy_after);
    let t = Tmux { bin, ..t };
    let out = run_reset(&t, None, WAIT, &Yes, None).await;
    assert!(matches!(out, ResetOutcome::Refused(_)), "{out:?}");
    assert!(
        argv(&dir).iter().all(|l| !l.starts_with("send-keys")),
        "{:?}",
        argv(&dir)
    );
}
