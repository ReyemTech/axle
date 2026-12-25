//! The `axl serve --role all` supervisor (`axle::supervise::run`) with fake children:
//! restart with backoff, giving up, stopping on a clean exit, signal forwarding, the kill
//! after the grace, and line prefixes.
#![cfg(unix)]

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axle::supervise::{ChildSpec, Outcome, Policy, Sink, Stream, run};

fn temp_dir(name: &str) -> PathBuf {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).unwrap();
    let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("axl-supervise-{name}-{suffix}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn child(dir: &Path, name: &'static str, body: &str) -> ChildSpec {
    let program = common::fake_bin::fake_bin(dir, name, &format!("#!/bin/sh\n{body}\n"));
    ChildSpec::new(name, program, Vec::new())
}

fn quick() -> Policy {
    Policy {
        first_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(80),
        stable_after: Duration::from_secs(60),
        max_failures: 4,
        window: Duration::from_secs(60),
        grace: Duration::from_secs(5),
    }
}

/// The lines a capturing sink kept, with their stream.
type Captured = Arc<Mutex<Vec<(Stream, String)>>>;

/// A sink that keeps every line.
fn capture() -> (Sink, Captured) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let kept = lines.clone();
    let sink: Sink = Arc::new(move |stream, line| {
        kept.lock()
            .unwrap()
            .push((stream, String::from_utf8_lossy(line).into_owned()));
    });
    (sink, lines)
}

fn lines_in(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |t| t.lines().count())
}

/// Runs until signalled, writing `term` on SIGTERM and exiting 0; writes `ready-<name>` once
/// the trap is in place.
const TRAPS_TERM: &str = "trap 'echo term > \"$(dirname \"$0\")/term-$(basename \"$0\")\"; exit 0' TERM\n: > \"$(dirname \"$0\")/ready-$(basename \"$0\")\"\nwhile :; do sleep 0.05; done";

/// Resolves once every path exists: a child that writes one has installed its trap.
async fn ready(paths: &[PathBuf]) {
    while !paths.iter().all(|p| p.exists()) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_failing_child_is_restarted_with_backoff_then_given_up_on() {
    let dir = temp_dir("flaky");
    let flaky = child(
        &dir,
        "flaky",
        "until [ -e \"$(dirname \"$0\")/ready-steady\" ]; do sleep 0.01; done\necho run >> \"$(dirname \"$0\")/runs\"\nexit 3",
    );
    let steady = child(&dir, "steady", TRAPS_TERM);
    let (sink, lines) = capture();
    let started = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        run(vec![flaky, steady], quick(), std::future::pending(), sink),
    )
    .await
    .expect("gave up in time");
    assert_eq!(
        outcome,
        Outcome::GaveUp {
            child: "flaky",
            failures: 4
        }
    );
    assert_eq!(outcome.exit_code(), 1);
    assert_eq!(lines_in(&dir.join("runs")), 4, "started four times");
    // Waits of 20, 40 and 80 ms between the four runs.
    assert!(started.elapsed() >= Duration::from_millis(140));
    // The other child was stopped with SIGTERM.
    assert!(dir.join("term-steady").exists());
    let log: Vec<String> = lines
        .lock()
        .unwrap()
        .iter()
        .map(|(_, l)| l.clone())
        .collect();
    for wait in [
        "restarting in 20 ms",
        "restarting in 40 ms",
        "restarting in 80 ms",
    ] {
        assert!(log.iter().any(|l| l.contains(wait)), "{wait}: {log:?}");
    }
    assert!(
        log.iter().any(|l| l.contains("flaky exited with status 3")),
        "{log:?}"
    );
    assert!(log.iter().any(|l| l.contains("giving up")), "{log:?}");
}

#[tokio::test]
async fn failures_outside_the_window_do_not_count() {
    let dir = temp_dir("window");
    let flaky = child(
        &dir,
        "flaky",
        "echo run >> \"$(dirname \"$0\")/runs\"\nexit 1",
    );
    let policy = Policy {
        window: Duration::from_millis(1),
        ..quick()
    };
    let (sink, _) = capture();
    let outcome = run(
        vec![flaky],
        policy,
        tokio::time::sleep(Duration::from_millis(600)),
        sink,
    )
    .await;
    assert_eq!(outcome, Outcome::Stopped, "never four failures within 1 ms");
    assert!(lines_in(&dir.join("runs")) > 4, "kept restarting");
}

#[tokio::test]
async fn the_stop_signal_reaches_every_child_as_sigterm() {
    let dir = temp_dir("signal");
    let web = child(&dir, "web", TRAPS_TERM);
    let worker = child(&dir, "worker", TRAPS_TERM);
    let (sink, _) = capture();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        run(
            vec![web, worker],
            quick(),
            ready(&[dir.join("ready-web"), dir.join("ready-worker")]),
            sink,
        ),
    )
    .await
    .expect("stopped in time");
    assert_eq!(outcome, Outcome::Stopped);
    assert_eq!(outcome.exit_code(), 0);
    assert!(dir.join("term-web").exists());
    assert!(dir.join("term-worker").exists());
}

#[tokio::test]
async fn a_child_that_ignores_sigterm_is_killed_after_the_grace() {
    let dir = temp_dir("stubborn");
    let stubborn = child(
        &dir,
        "stubborn",
        "trap '' TERM\n: > \"$(dirname \"$0\")/ready-stubborn\"\nwhile :; do sleep 0.05; done",
    );
    let policy = Policy {
        grace: Duration::from_millis(300),
        ..quick()
    };
    let (sink, lines) = capture();
    let started = Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        run(
            vec![stubborn],
            policy,
            ready(&[dir.join("ready-stubborn")]),
            sink,
        ),
    )
    .await
    .expect("killed in time");
    assert_eq!(outcome, Outcome::Stopped);
    // The stop waits for the trap, so SIGTERM is ignored and the kill comes after the grace.
    assert!(started.elapsed() >= policy.grace);
    let log: Vec<String> = lines
        .lock()
        .unwrap()
        .iter()
        .map(|(_, l)| l.clone())
        .collect();
    assert!(log.iter().any(|l| l.contains("did not stop")), "{log:?}");
}

#[tokio::test]
async fn a_clean_exit_stops_the_other_child_and_the_supervisor() {
    let dir = temp_dir("clean");
    let done = child(
        &dir,
        "web",
        "until [ -e \"$(dirname \"$0\")/ready-worker\" ]; do sleep 0.01; done\nexit 0",
    );
    let worker = child(&dir, "worker", TRAPS_TERM);
    let (sink, _) = capture();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        run(vec![done, worker], quick(), std::future::pending(), sink),
    )
    .await
    .expect("stopped in time");
    assert_eq!(outcome, Outcome::Stopped);
    assert!(dir.join("term-worker").exists());
}

#[tokio::test]
async fn every_child_line_carries_its_name_and_stream() {
    let dir = temp_dir("prefix");
    let web = child(
        &dir,
        "web",
        "echo hello\necho oops >&2\nprintf 'no newline'\nexit 0",
    );
    let (sink, lines) = capture();
    run(vec![web], quick(), std::future::pending(), sink).await;
    // The readers may finish just after the child: give them a moment.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let lines = lines.lock().unwrap().clone();
    assert!(
        lines.contains(&(Stream::Out, "[web] hello\n".into())),
        "{lines:?}"
    );
    assert!(
        lines.contains(&(Stream::Err, "[web] oops\n".into())),
        "{lines:?}"
    );
    assert!(
        lines.contains(&(Stream::Out, "[web] no newline\n".into())),
        "{lines:?}"
    );
}

#[tokio::test]
async fn a_child_is_told_it_is_supervised_and_gets_its_env() {
    let dir = temp_dir("env");
    let mut spec = child(
        &dir,
        "worker",
        "echo \"$AXL_SUPERVISED/${AXL_ROLE-unset}/$EXTRA\"\nexit 0",
    );
    spec.env = vec![
        ("AXL_ROLE".into(), None),
        ("EXTRA".into(), Some("yes".into())),
    ];
    let (sink, lines) = capture();
    run(vec![spec], quick(), std::future::pending(), sink).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let lines = lines.lock().unwrap().clone();
    assert!(
        lines.contains(&(Stream::Out, "[worker] 1/unset/yes\n".into())),
        "{lines:?}"
    );
}

/// What one child reports it listens on reaches another's stdin as a `worker-addr` line,
/// at its start and again when the first restarts on another address.
#[tokio::test]
async fn a_reported_address_reaches_the_other_childs_stdin() {
    let dir = temp_dir("hears");
    let mut worker = child(
        &dir,
        "worker",
        "echo 'axl: starting on http://127.0.0.1:45678 (/healthz ok)' >&2\nwhile :; do sleep 0.05; done",
    );
    let mut web = child(
        &dir,
        "web",
        "while read -r line; do echo \"$line\" >> \"$(dirname \"$0\")/heard\"; done",
    );
    let (reports, hears) = tokio::sync::watch::channel(None);
    worker.reports = Some(reports);
    web.hears = Some(hears);
    let (sink, _) = capture();
    let heard = dir.join("heard");
    let outcome = run(
        vec![web, worker],
        quick(),
        async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !std::fs::read_to_string(&heard).is_ok_and(|t| t.contains("45678")) {
                assert!(Instant::now() < deadline, "nothing heard");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        },
        sink,
    )
    .await;
    assert_eq!(outcome, Outcome::Stopped);
    assert_eq!(
        std::fs::read_to_string(&heard).unwrap(),
        "worker-addr 127.0.0.1:45678\n"
    );
}
