//! `axl watch [--once | --rewake] [--session <id> | --session-from-hook]`: the receiver for
//! a harness that only an agent-run background task (or an `asyncRewake` hook) can wake
//! (harness adapters design, "Receiver lease" and step 6).
//!
//! It finds the session's file (`~/.axl/sessions/<harness-pid>.json`), opens the session's
//! `/v1/events` stream, then claims the session's receiver lease. Exactly one watcher holds
//! it, so exactly one prints each wake:
//!
//! - **No mode flag:** a persistent monitor. Each `WakeRequested` is printed on stdout and
//!   reported `sent`; it keeps running.
//! - **`--once`:** prints the first wake on stdout, reports it, and exits 0.
//! - **`--rewake`:** an `asyncRewake` waiter. It takes the lease over from an older waiter
//!   (`replace: true`, the re-arm), prints the first wake on stderr and exits 2.
//!
//! Without `--rewake`, a watcher that finds another live watcher holding the lease refuses
//! to start (exit 1, one stderr line). A watcher renews every 10 s; when a renewal finds the
//! lease taken over it exits 0 without printing anything, and it re-checks the lease before
//! printing each wake, so a superseded watcher never prints one. It exits 0 when its
//! harness process is gone. Server outages are retried quietly; it fails open.
//!
//! In `--rewake` mode (a hook) every outcome other than a wake exits 0, so a harness is
//! never blocked by Axle.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::Deserialize;

use crate::bridge::receiver::{RENEW, ReceiverClaim, ReceiverClient, Rejected};
use crate::bridge::session_file::{self, SessionInfo};
use crate::bridge::sse::SseParser;
use crate::domain::{SessionId, TaskId};

/// Overrides the renewal interval, in ms (tests only).
pub const RENEW_ENV: &str = "AXL_WATCH_RENEW_MS";
/// Overrides how often the harness process is checked, in ms (tests only).
pub const POLL_ENV: &str = "AXL_WATCH_POLL_MS";
/// How often the harness process is checked.
const POLL: Duration = Duration::from_secs(1);
/// The longest the stream may stay silent (the server's keep-alive comes every 15 s).
const STREAM_IDLE: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How far up the process tree `--session-from-hook` looks for the session file.
const ANCESTOR_DEPTH: usize = 8;
/// The hook payload is read for at most this long.
const STDIN_WAIT: Duration = Duration::from_millis(500);
/// The exit code that makes an `asyncRewake` hook wake the model.
pub const REWAKE_EXIT: u8 = 2;
/// Wake ids remembered, so one re-sent after a reconnect is printed once.
const SEEN_KEEP: usize = 256;

#[derive(Debug, Clone, Default, clap::Args)]
pub struct WatchArgs {
    /// Print the first wake on stdout and exit 0 (a one-shot background task)
    #[arg(long, conflicts_with = "rewake")]
    pub once: bool,
    /// Run as an asyncRewake hook: take over from an older waiter, print the first wake on
    /// stderr and exit 2
    #[arg(long)]
    pub rewake: bool,
    /// Find the session as a hook does: read the hook payload on stdin and use the session
    /// file of the nearest ancestor process
    #[arg(long, conflicts_with = "session")]
    pub session_from_hook: bool,
    /// The Axle session to watch (the command the hook prints has it filled in)
    #[arg(long, value_name = "ID")]
    pub session: Option<SessionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Stream,
    Once,
    Rewake,
}

/// How a watch ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// Printed a wake in a one-shot mode.
    Woke,
    /// Another watcher took the lease over, or the harness is gone: nothing to say.
    Quiet,
    /// Another live watcher holds the lease.
    Refused(String),
    /// Something is wrong; the line says what.
    Failed(String),
}

/// Runs `axl watch`.
pub async fn run(args: WatchArgs) -> ExitCode {
    let mode = if args.rewake {
        Mode::Rewake
    } else if args.once {
        Mode::Once
    } else {
        Mode::Stream
    };
    let end = watch(&args, mode).await;
    match (end, mode) {
        (End::Woke, Mode::Rewake) => ExitCode::from(REWAKE_EXIT),
        (End::Woke | End::Quiet, _) => ExitCode::SUCCESS,
        (End::Refused(line) | End::Failed(line), Mode::Rewake) => {
            // A hook fails open: say why, wake nothing.
            eprintln!("axl watch: {line}");
            ExitCode::SUCCESS
        }
        (End::Refused(line) | End::Failed(line), _) => {
            eprintln!("axl watch: {line}");
            ExitCode::FAILURE
        }
    }
}

fn env_ms(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(default, Duration::from_millis)
}

async fn watch(args: &WatchArgs, mode: Mode) -> End {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| !h.as_os_str().is_empty())
    else {
        return End::Failed("HOME is not set".into());
    };
    if args.session_from_hook {
        drain_stdin();
    }
    let found = match (args.session, args.session_from_hook) {
        (Some(id), _) => find_by_id(&home, id),
        (None, true) => find_by_ancestor(&home),
        (None, false) => {
            return End::Failed(
                "name the session: --session <id> (as the hook prints it) or \
                 --session-from-hook"
                    .into(),
            );
        }
    };
    let Some((harness_pid, info)) = found else {
        return End::Failed("no running Axle session found for this watcher".into());
    };
    let env_token = std::env::var("AXL_TOKEN").ok();
    let token = match crate::client::read_token_for(
        env_token.as_deref(),
        &crate::client::AxlDir::new(&home),
        info.server_name(),
    ) {
        Ok(t) => t,
        Err(e) => return End::Failed(e),
    };
    let client = match ReceiverClient::new(
        &info.server_url,
        token,
        info.session_id,
        ReceiverClient::new_receiver_id(),
        info.client_headers(),
    ) {
        Ok(c) => c,
        Err(e) => return End::Failed(e),
    };
    let stream_http = match reqwest::Client::builder()
        .default_headers(info.client_headers())
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
    {
        Ok(h) => h,
        Err(e) => return End::Failed(format!("http client: {e}")),
    };
    Watcher {
        client,
        stream_http,
        harness_pid,
        session_file: session_file::path(&home, harness_pid),
        mode,
        renew: env_ms(RENEW_ENV, RENEW),
        poll: env_ms(POLL_ENV, POLL),
    }
    .serve()
    .await
}

struct Watcher {
    client: ReceiverClient,
    stream_http: reqwest::Client,
    harness_pid: u32,
    /// `~/.axl/sessions/<harness-pid>.json`, beside which `.watch_cursor` lives.
    session_file: PathBuf,
    mode: Mode,
    renew: Duration,
    poll: Duration,
}

/// What a `WakeRequested` (or `AutonomyWakeRequested`) carries that a watcher uses.
#[derive(Debug, Deserialize)]
struct WakeData {
    session: SessionId,
    task: Option<TaskId>,
    /// The `WakeTrigger` that caused it (`direct_message`, `review_changes`, …); absent
    /// from older servers.
    #[serde(default)]
    trigger: Option<String>,
    text: String,
    #[serde(default)]
    id: Option<String>,
}

/// The triggers of an inbox wake: mail to the session or its agent, with no task. These
/// are what a reconcile notice also announces; every other wake (review, CI, autonomy,
/// new work, a thread post) is about a task and always prints.
const MAIL_TRIGGERS: [&str; 3] = ["direct_message", "human_reply", "peer_message"];

impl WakeData {
    /// Whether this is an inbox (mail) wake, by its `trigger` field and the absence of a
    /// task. An unknown or missing trigger counts as a task wake, so it prints.
    fn is_mail(&self) -> bool {
        self.task.is_none()
            && self
                .trigger
                .as_deref()
                .is_some_and(|t| MAIL_TRIGGERS.contains(&t))
    }
}

struct Wake {
    data: WakeData,
    autonomy: bool,
}

/// What the stream reader hands the watcher.
enum Signal {
    Wake(Wake),
    /// The stream was (re)opened or lagged: a wake routed in the gap may be lost, so the
    /// watcher re-reads durable state (the session's unread mail).
    Reconcile,
}

impl Watcher {
    async fn serve(self) -> End {
        // Subscribe before claiming, so no wake routed right after the claim is missed.
        let first = loop {
            if !alive(self.harness_pid) {
                return End::Quiet;
            }
            match self.client.events(&self.stream_http).await {
                Ok(res) => break res,
                Err(Rejected::Unreachable(_)) => tokio::time::sleep(self.renew).await,
                Err(e) => return End::Failed(e.to_string()),
            }
        };
        loop {
            if !alive(self.harness_pid) {
                return End::Quiet;
            }
            match self.client.claim(self.mode == Mode::Rewake).await {
                Ok(ReceiverClaim::Held { .. }) => break,
                Ok(ReceiverClaim::Taken { ttl_s }) => {
                    return End::Refused(format!(
                        "another axl watch already serves session {} (its lease ends in {ttl_s} s \
                         unless renewed); not starting a second one",
                        self.client.session()
                    ));
                }
                Err(Rejected::Unreachable(_)) => tokio::time::sleep(self.renew).await,
                Err(e) => return End::Failed(e.to_string()),
            }
        }
        let (tx, mut signals) = tokio::sync::mpsc::unbounded_channel();
        let reader = tokio::spawn(read_stream(
            self.client.clone(),
            self.stream_http.clone(),
            first,
            tx.clone(),
            self.renew,
        ));
        let end = self.hold(&mut signals, &tx).await;
        reader.abort();
        end
    }

    /// Ends the watch after a clean exit (a wake printed in a one-shot mode, the harness
    /// gone, a signal): gives the lease up so the next watcher can claim it at once and the
    /// session stops counting as wakeable through this one. Never after a takeover.
    async fn release(&self, end: End) -> End {
        let _ = self.client.release().await;
        end
    }

    /// Holds the lease and prints wakes until the mode is done, the lease is taken over or
    /// the harness is gone.
    async fn hold(
        &self,
        signals: &mut tokio::sync::mpsc::UnboundedReceiver<Signal>,
        tx: &tokio::sync::mpsc::UnboundedSender<Signal>,
    ) -> End {
        let mut renew = tokio::time::interval(self.renew);
        renew.tick().await;
        let mut poll = tokio::time::interval(self.poll);
        let mut seen: Vec<String> = Vec::new();
        // A wake consumed while the lease could not be confirmed (an outage on the pre-print
        // renewal) was not printed: once a renewal succeeds again, durable state is
        // re-read, so its mail is still announced without waiting for a stream interruption.
        let mut reconcile_owed = false;
        let stop = stop_signal();
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => return self.release(End::Quiet).await,
                _ = poll.tick() => {
                    if !alive(self.harness_pid) {
                        return self.release(End::Quiet).await;
                    }
                }
                _ = renew.tick() => match self.client.renew().await {
                    Ok(true) => {
                        if std::mem::take(&mut reconcile_owed) {
                            let _ = tx.send(Signal::Reconcile);
                        }
                    }
                    // Taken over: leave without a word, and without touching its lease.
                    Ok(false) => return End::Quiet,
                    Err(Rejected::NotFound) => {
                        return End::Failed(Rejected::NotFound.to_string());
                    }
                    // An outage or a refusal is retried at the next renewal.
                    Err(_) => {}
                },
                signal = signals.recv() => {
                    let Some(signal) = signal else {
                        return End::Failed("the event stream ended".into());
                    };
                    let (text, task, wake_id, reconciled, mail) = match signal {
                        Signal::Wake(wake) => {
                            if !self.wanted(&wake, &seen).await {
                                continue;
                            }
                            let mail = wake.data.is_mail();
                            (wake.data.text, wake.data.task, wake.data.id, false, mail)
                        }
                        Signal::Reconcile => {
                            let cursor = self.read_cursor();
                            match self.client.pending(cursor.as_deref()).await {
                                Ok(Some(p)) if p.wake => {
                                    (mail_notice(p.count as usize), None, None, true, true)
                                }
                                // The server cannot say now: read durable state again once a
                                // renewal succeeds.
                                Err(_) => {
                                    reconcile_owed = true;
                                    continue;
                                }
                                // Mail held for now (paused, quiet hours, busy with peer mail):
                                // the router will not resend its wake, so ask again later.
                                Ok(Some(p)) if p.held > 0 => {
                                    reconcile_owed = true;
                                    continue;
                                }
                                // Nothing that would wake it, or the lease is gone (the next
                                // renewal says so).
                                _ => continue,
                            }
                        }
                    };
                    // Print only while this watcher still holds the lease: a superseded one
                    // must stay silent so the session is woken once.
                    match self.client.renew().await {
                        Ok(true) => {}
                        Ok(false) => return End::Quiet,
                        Err(_) => {
                            reconcile_owed = true;
                            continue;
                        }
                    }
                    // The newest mail this print accounts for, read just before printing (a
                    // stream wake names no messages): mail sent after it stays after the
                    // cursor and is still found by the next reconcile.
                    let (next, newer) =
                        match self.client.pending(self.read_cursor().as_deref()).await {
                            Ok(Some(p)) => (p.cursor, p.newer),
                            // The lease went in the meantime: print nothing.
                            Ok(None) => continue,
                            Err(_) => (None, None),
                        };
                    // A mail wake whose mail an earlier print (a reconcile notice, in either
                    // order) already announced has nothing left to say: no mail newer than
                    // the cursor. It is settled without printing. Task wakes always print.
                    if mail && !reconciled && newer == Some(0) {
                        if let Some(id) = wake_id {
                            seen.push(id);
                            if seen.len() > SEEN_KEEP {
                                seen.remove(0);
                            }
                        }
                        let _ = self.client.report_sent(task).await;
                        continue;
                    }
                    self.print(&text);
                    // Advanced only after a print that announced mail (a reconcile notice or
                    // a mail wake), while holding the lease: neither this watcher after a
                    // reconnect nor the next one announces that mail again. A task wake
                    // announces no mail, so it never moves the cursor: mail that arrived
                    // meanwhile is still found by the next reconcile or mail wake.
                    if mail
                        && let Some(next) = next
                    {
                        self.write_cursor(&next);
                    }
                    if let Some(id) = wake_id {
                        seen.push(id);
                        if seen.len() > SEEN_KEEP {
                            seen.remove(0);
                        }
                    }
                    if !reconciled || task.is_some() {
                        let _ = self.client.report_sent(task).await;
                    }
                    if self.mode != Mode::Stream {
                        return self.release(End::Woke).await;
                    }
                }
            }
        }
    }

    /// Whether a wake off the stream is this watcher's to print: this session's, not one it
    /// already printed, and (for an autonomy wake) still holding its reservation.
    async fn wanted(&self, wake: &Wake, seen: &[String]) -> bool {
        if wake.data.session != self.client.session() {
            return false;
        }
        if wake.data.id.as_ref().is_some_and(|id| seen.contains(id)) {
            return false;
        }
        if wake.autonomy {
            let Some(id) = wake.data.id.as_deref() else {
                return false;
            };
            return self.client.validate_wake(id).await;
        }
        true
    }

    /// The newest message this session's watchers have accounted for (`<pid>.watch_cursor`,
    /// `{session_id, message_id}`), or `None` on a first run or for another session's file.
    /// Mail the hooks already showed is excluded on the server (it is delivered), so no
    /// `.seen` list is read here.
    fn read_cursor(&self) -> Option<String> {
        let c: Cursor = session_file::read_json(&cursor_path(&self.session_file))?;
        (c.session_id == self.client.session()).then_some(c.message_id)
    }

    /// Records `id` as the session's cursor (0600, replaced atomically).
    fn write_cursor(&self, id: &str) {
        let _ = session_file::write_private_json(
            &cursor_path(&self.session_file),
            &Cursor {
                session_id: self.client.session(),
                message_id: id.to_string(),
            },
        );
    }

    fn print(&self, text: &str) {
        if self.mode == Mode::Rewake {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{text}");
            let _ = err.flush();
        } else {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{text}");
            let _ = out.flush();
        }
    }
}

/// What a watcher prints for mail found by re-reading the inbox. It carries no peer-written
/// text: the agent reads the messages, framed, through `fetch_inbox`.
pub fn mail_notice(count: usize) -> String {
    let what = if count == 1 {
        "1 unread Axle message is".to_string()
    } else {
        format!("{count} unread Axle messages are")
    };
    format!("[axle] {what} waiting for this session. Read them with fetch_inbox.")
}

/// Resolves on Ctrl-C, SIGTERM or SIGHUP (the terminal went away: `tmux kill-server`, a
/// closed window); never, if none can be listened for.
async fn stop_signal() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let on = |kind: tokio::signal::unix::SignalKind| async move {
        match tokio::signal::unix::signal(kind) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        () = interrupt => {}
        () = on(tokio::signal::unix::SignalKind::terminate()) => {}
        () = on(tokio::signal::unix::SignalKind::hangup()) => {}
    }
}

/// What `<pid>.watch_cursor` holds.
#[derive(Debug, serde::Serialize, Deserialize)]
struct Cursor {
    session_id: SessionId,
    message_id: String,
}

/// `<pid>.watch_cursor`, beside the session file.
fn cursor_path(session_file: &Path) -> PathBuf {
    session_file.with_extension("watch_cursor")
}

/// Reads the stream into `tx`, reconnecting after `delay` whenever it ends or fails. Every
/// (re)connect, the first included, and every `Lagged` event also sends
/// [`Signal::Reconcile`]. Ends when the receiving side is gone.
async fn read_stream(
    client: ReceiverClient,
    http: reqwest::Client,
    first: reqwest::Response,
    tx: tokio::sync::mpsc::UnboundedSender<Signal>,
    delay: Duration,
) {
    let mut response = Some(first);
    loop {
        let res = match response.take() {
            Some(r) => Some(r),
            None => client.events(&http).await.ok(),
        };
        if let Some(mut res) = res {
            if tx.send(Signal::Reconcile).is_err() {
                return;
            }
            let mut parser = SseParser::default();
            loop {
                let chunk = match tokio::time::timeout(STREAM_IDLE, res.chunk()).await {
                    Ok(Ok(Some(chunk))) => chunk,
                    _ => break,
                };
                for (event, data) in parser.push(&chunk) {
                    let Some(signal) = signal_for(&event, &data) else {
                        continue;
                    };
                    if tx.send(signal).is_err() {
                        return;
                    }
                }
            }
        }
        if tx.is_closed() {
            return;
        }
        tokio::time::sleep(delay).await;
    }
}

/// What one stream event means to a watcher.
fn signal_for(event: &str, data: &str) -> Option<Signal> {
    let autonomy = match event {
        "WakeRequested" => false,
        "AutonomyWakeRequested" => true,
        "Lagged" => return Some(Signal::Reconcile),
        _ => return None,
    };
    let data = serde_json::from_str::<WakeData>(data).ok()?;
    Some(Signal::Wake(Wake { data, autonomy }))
}

/// Whether process `pid` still exists.
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists and may be signalled.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Reads and drops the hook payload, for at most [`STDIN_WAIT`]: a hook must not leave its
/// harness writing into a pipe nobody reads.
fn drain_stdin() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin().lock(), &mut sink);
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(STDIN_WAIT);
}

/// The session file naming `session` whose harness is still running.
fn find_by_id(home: &Path, session: SessionId) -> Option<(u32, SessionInfo)> {
    let dir = home.join(".axl").join("sessions");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let pid: u32 = name.to_str()?.strip_suffix(".json")?.parse().ok()?;
            let info: SessionInfo =
                serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
            (info.session_id == session && alive(pid)).then_some((pid, info))
        })
        .next()
}

/// The session file of the nearest ancestor process that has one (as a hook finds it): with
/// explicit server environment (`session_mode::Pinned`), only one on that server.
fn find_by_ancestor(home: &Path) -> Option<(u32, SessionInfo)> {
    let (pid, info) = nearest_session(home)?;
    let pinned = crate::session_mode::Pinned::from_env(&|k| std::env::var(k).ok(), home);
    crate::session_mode::accept(pinned.as_ref(), info).map(|info| (pid, info))
}

fn nearest_session(home: &Path) -> Option<(u32, SessionInfo)> {
    // SAFETY: getppid has no preconditions and cannot fail.
    let mut pid = unsafe { libc::getppid() } as u32;
    for _ in 0..ANCESTOR_DEPTH {
        if pid <= 1 {
            return None;
        }
        if let Ok(bytes) = std::fs::read(session_file::path(home, pid))
            && let Ok(info) = serde_json::from_slice::<SessionInfo>(&bytes)
        {
            return Some((pid, info));
        }
        pid = parent_of(pid)?;
    }
    None
}

fn parent_of(pid: u32) -> Option<u32> {
    let out = std::process::Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_alive_and_a_bogus_pid_is_not() {
        assert!(alive(std::process::id()));
        assert!(!alive(0));
        assert!(!alive(u32::MAX));
    }

    #[test]
    fn lagged_means_reconcile() {
        assert!(matches!(
            signal_for("Lagged", "12"),
            Some(Signal::Reconcile)
        ));
        assert!(signal_for("MessageCreated", "{}").is_none());
        let session = SessionId::new();
        let data = format!(r#"{{"session":"{session}","task":null,"text":"hi","id":"w1"}}"#);
        match signal_for("AutonomyWakeRequested", &data) {
            Some(Signal::Wake(w)) => assert!(w.autonomy && w.data.text == "hi"),
            _ => panic!("an autonomy wake"),
        }
    }

    #[test]
    fn mail_notice_counts() {
        assert!(mail_notice(1).contains("1 unread Axle message is"));
        assert!(mail_notice(3).contains("3 unread Axle messages are"));
    }

    #[test]
    fn find_by_id_skips_dead_harnesses() {
        let home = std::env::temp_dir().join(format!("axl-watch-{}", uuid::Uuid::now_v7()));
        let session = SessionId::new();
        let info = SessionInfo {
            session_id: session,
            project_key: None,
            server_url: "http://127.0.0.1:1".into(),
            harness: "gemini".into(),
            server: None,
            scope: None,
            harness_session: None,
            workspace: None,
            fleet_run: None,
        };
        let live = session_file::path(&home, std::process::id());
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(&live, serde_json::to_vec(&info).unwrap()).unwrap();
        assert_eq!(
            find_by_id(&home, session),
            Some((std::process::id(), info.clone()))
        );
        assert_eq!(find_by_id(&home, SessionId::new()), None);
        std::fs::remove_file(&live).unwrap();
        // A file left behind by a harness that is gone does not count.
        let dead = session_file::path(&home, 999_999);
        std::fs::write(&dead, serde_json::to_vec(&info).unwrap()).unwrap();
        assert_eq!(find_by_id(&home, session), None);
        let _ = std::fs::remove_dir_all(&home);
    }
}
