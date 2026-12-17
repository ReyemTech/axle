//! `axl serve --role all`: a small supervisor that runs the `web` and `worker` roles as two
//! child processes of the same binary (docs/architecture.md#process-roles).
//!
//! It spawns each child with a piped stdin (a supervised child stops when it reads EOF, so
//! a supervisor killed outright leaves no orphan holding the ports), prefixes each line the
//! child writes with `[web] ` or `[worker] `, restarts a child that fails after a backoff
//! ([`Policy`]), and gives up, stopping the other child, when one fails too often. On the
//! stop signal it sends SIGTERM to both children, waits [`Policy::grace`], then kills them.
//! A child that exits with status 0 stopped on purpose (it got the signal too): the
//! supervisor then stops the other and returns.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::Instant;

pub mod metrics;

/// Set on each child: it is supervised, and stops when its stdin closes.
pub const SUPERVISED_ENV: &str = "AXL_SUPERVISED";

/// The line a supervisor writes to a child's stdin to tell it the worker's address.
const WORKER_ADDR_LINE: &str = "worker-addr ";

/// One child process.
#[derive(Debug, Clone)]
pub struct ChildSpec {
    /// `web` or `worker`: the line prefix and the name in the supervisor's log.
    pub name: &'static str,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Variables set (`Some`) or removed (`None`) on top of the supervisor's environment.
    pub env: Vec<(OsString, Option<OsString>)>,
    /// Gets the address this child reports it listens on (its `axl: starting on http://…`
    /// or `axl: listening on http://…` line), each time it starts.
    pub reports: Option<watch::Sender<Option<String>>>,
    /// Is told, on its stdin, every address `reports` of another child carries: at start
    /// and on each change.
    pub hears: Option<watch::Receiver<Option<String>>>,
}

impl ChildSpec {
    /// A child with nothing to report or hear.
    pub fn new(name: &'static str, program: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            name,
            program,
            args,
            env: Vec::new(),
            reports: None,
            hears: None,
        }
    }
}

/// Restart and stop timings.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// The wait before the first restart; it doubles after each failure.
    pub first_backoff: Duration,
    pub max_backoff: Duration,
    /// A child that ran this long before failing restarts after `first_backoff` again.
    pub stable_after: Duration,
    /// Failures of one child within `window` that make the supervisor give up.
    pub max_failures: usize,
    pub window: Duration,
    /// How long the children get to exit after SIGTERM before they are killed.
    pub grace: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            first_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
            max_failures: 5,
            window: Duration::from_secs(300),
            grace: Duration::from_secs(12),
        }
    }
}

/// The restart wait of one child: `first_backoff`, doubling to `max_backoff`, back to
/// `first_backoff` after a run of at least `stable_after`.
#[derive(Debug, Clone)]
pub struct Backoff {
    policy: Policy,
    next: Duration,
}

impl Backoff {
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            next: policy.first_backoff,
        }
    }

    /// The wait before restarting a child that failed after running `ran_for`.
    pub fn after_failure(&mut self, ran_for: Duration) -> Duration {
        if ran_for >= self.policy.stable_after {
            self.next = self.policy.first_backoff;
        }
        let wait = self.next;
        self.next = (self.next * 2).min(self.policy.max_backoff);
        wait
    }
}

/// How the supervisor ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Stopped by the signal, or because a child exited cleanly.
    Stopped,
    /// `child` failed `failures` times within the window.
    GaveUp {
        child: &'static str,
        failures: usize,
    },
}

impl Outcome {
    /// The supervisor's exit code: 0 when stopped, 1 when it gave up.
    pub fn exit_code(&self) -> i32 {
        match self {
            Outcome::Stopped => 0,
            Outcome::GaveUp { .. } => 1,
        }
    }
}

/// Which stream a child's line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

/// Where prefixed child lines and the supervisor's own lines go: one whole line (with its
/// newline) per call.
pub type Sink = Arc<dyn Fn(Stream, &[u8]) + Send + Sync>;

/// Writes to this process's stdout and stderr, one line per write.
pub fn std_sink() -> Sink {
    Arc::new(|stream, line| {
        use std::io::Write;
        let _ = match stream {
            Stream::Out => std::io::stdout().lock().write_all(line),
            Stream::Err => std::io::stderr().lock().write_all(line),
        };
    })
}

fn say(sink: &Sink, text: &str) {
    sink(Stream::Err, format!("axl: supervisor: {text}\n").as_bytes());
}

/// Runs `children` until `stop` resolves, a child exits cleanly, or one gives up.
pub async fn run(
    children: Vec<ChildSpec>,
    policy: Policy,
    stop: impl Future<Output = ()>,
    sink: Sink,
) -> Outcome {
    let (stopping, stop_rx) = watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();
    for spec in children {
        tasks.spawn(keep(spec, policy, stop_rx.clone(), sink.clone()));
    }
    let mut outcome = Outcome::Stopped;
    tokio::pin!(stop);
    let first = tokio::select! {
        () = &mut stop => None,
        ended = tasks.join_next() => ended,
    };
    if let Some(Ok(Some(gave_up))) = first {
        outcome = gave_up;
    }
    // The signal, a clean exit or a give-up: every path stops the rest.
    stopping.send_replace(true);
    while let Some(ended) = tasks.join_next().await {
        if let Ok(Some(gave_up)) = ended
            && outcome == Outcome::Stopped
        {
            outcome = gave_up;
        }
    }
    outcome
}

/// Keeps one child running until `stop` turns true or it exits cleanly (`None`), or gives
/// up (`Some`).
async fn keep(
    spec: ChildSpec,
    policy: Policy,
    mut stop: watch::Receiver<bool>,
    sink: Sink,
) -> Option<Outcome> {
    let mut backoff = Backoff::new(policy);
    let mut failures: VecDeque<Instant> = VecDeque::new();
    loop {
        if *stop.borrow() {
            return None;
        }
        let started = Instant::now();
        let failed = match spawn(&spec, &sink) {
            // `stdin` stays open while the child runs (`Child::wait` would close it).
            Ok((mut child, mut stdin)) => {
                tokio::select! {
                    status = child.wait() => match status {
                        Ok(status) if status.success() => {
                            say(&sink, &format!("{} exited cleanly; stopping", spec.name));
                            return None;
                        }
                        Ok(status) => describe(status),
                        Err(e) => format!("could not be waited for: {e}"),
                    },
                    () = stopped(&mut stop) => {
                        // EOF on stdin is a stop too: close it with the signal.
                        stdin.close();
                        terminate(&mut child, policy.grace, spec.name, &sink).await;
                        return None;
                    }
                }
            }
            Err(e) => format!("could not start: {e}"),
        };
        let now = Instant::now();
        failures.push_back(now);
        while failures
            .front()
            .is_some_and(|t| now.duration_since(*t) > policy.window)
        {
            failures.pop_front();
        }
        if failures.len() >= policy.max_failures {
            say(
                &sink,
                &format!(
                    "{} {failed}; it failed {} times in {}s, giving up",
                    spec.name,
                    failures.len(),
                    policy.window.as_secs()
                ),
            );
            return Some(Outcome::GaveUp {
                child: spec.name,
                failures: failures.len(),
            });
        }
        let wait = backoff.after_failure(now.duration_since(started));
        say(
            &sink,
            &format!(
                "{} {failed}; restarting in {} ms",
                spec.name,
                wait.as_millis()
            ),
        );
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = stopped(&mut stop) => return None,
        }
    }
}

/// Resolves once `stop` is true (or its sender is gone).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

fn describe(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("was killed by signal {signal}");
        }
    }
    match status.code() {
        Some(code) => format!("exited with status {code}"),
        None => "exited".to_string(),
    }
}

/// A running child's stdin: held open, or fed by a task that writes what the child hears.
struct ChildIn {
    held: Option<tokio::process::ChildStdin>,
    feeder: Option<tokio::task::JoinHandle<()>>,
}

impl ChildIn {
    fn close(&mut self) {
        self.held = None;
        if let Some(feeder) = self.feeder.take() {
            feeder.abort();
        }
    }
}

impl Drop for ChildIn {
    fn drop(&mut self) {
        self.close();
    }
}

/// Writes each address `hears` carries to `stdin` as a `worker-addr` line, until the
/// channel closes (the stdin then stays open until the task is aborted).
async fn feed(mut stdin: tokio::process::ChildStdin, mut hears: watch::Receiver<Option<String>>) {
    use tokio::io::AsyncWriteExt;
    loop {
        let addr = hears.borrow_and_update().clone();
        if let Some(addr) = addr {
            let line = format!("{WORKER_ADDR_LINE}{addr}\n");
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                return;
            }
        }
        if hears.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

/// The address in a child's `axl: starting on http://ADDR …` or `axl: listening on
/// http://ADDR` line.
fn reported_addr(line: &str) -> Option<String> {
    let rest = line
        .trim()
        .strip_prefix("axl: starting on http://")
        .or_else(|| line.trim().strip_prefix("axl: listening on http://"))?;
    let addr = rest.split_whitespace().next()?;
    addr.parse::<std::net::SocketAddr>().ok()?;
    Some(addr.to_string())
}

/// Starts `spec`'s process with its output going through `sink`; its stdin is returned to be
/// held for as long as it runs.
fn spawn(spec: &ChildSpec, sink: &Sink) -> std::io::Result<(Child, ChildIn)> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .env(SUPERVISED_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in &spec.env {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    let mut child = cmd.spawn()?;
    let prefix = format!("[{}] ", spec.name);
    if let Some(out) = child.stdout.take() {
        tokio::spawn(copy_lines(
            out,
            prefix.clone(),
            Stream::Out,
            sink.clone(),
            spec.reports.clone(),
        ));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(copy_lines(
            err,
            prefix,
            Stream::Err,
            sink.clone(),
            spec.reports.clone(),
        ));
    }
    // Held by the caller, not left in the `Child`: `Child::wait` closes the stdin it holds,
    // and a supervised child stops at EOF. It closes when the child exited, and when this
    // process dies.
    let stdin = child.stdin.take();
    let input = match (stdin, spec.hears.clone()) {
        (Some(stdin), Some(hears)) => ChildIn {
            held: None,
            feeder: Some(tokio::spawn(feed(stdin, hears))),
        },
        (held, _) => ChildIn { held, feeder: None },
    };
    Ok((child, input))
}

async fn copy_lines(
    from: impl AsyncRead + Unpin,
    prefix: String,
    stream: Stream,
    sink: Sink,
    reports: Option<watch::Sender<Option<String>>>,
) {
    let mut reader = BufReader::new(from);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                if line.last() != Some(&b'\n') {
                    line.push(b'\n');
                }
                if let Some(reports) = &reports
                    && let Some(addr) = reported_addr(&String::from_utf8_lossy(&line))
                {
                    reports.send_if_modified(|old| {
                        let changed = old.as_deref() != Some(addr.as_str());
                        *old = Some(addr);
                        changed
                    });
                }
                let mut out = Vec::with_capacity(prefix.len() + line.len());
                out.extend_from_slice(prefix.as_bytes());
                out.extend_from_slice(&line);
                sink(stream, &out);
            }
        }
    }
}

/// SIGTERM, up to `grace` for the child to exit, then SIGKILL.
async fn terminate(child: &mut Child, grace: Duration, name: &str, sink: &Sink) {
    if let Some(pid) = child.id() {
        #[cfg(unix)]
        {
            // SAFETY: `kill` with a pid this process spawned and has not reaped.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        #[cfg(not(unix))]
        let _ = pid;
    }
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        say(
            sink,
            &format!(
                "{name} did not stop within {}s; killing it",
                grace.as_secs()
            ),
        );
        let _ = child.kill().await;
    }
}

static WORKER_ADDR: std::sync::RwLock<Option<std::net::SocketAddr>> = std::sync::RwLock::new(None);

/// In a supervised web child: the worker child's address, as the supervisor last said
/// (`None` until it has).
pub fn supervised_worker_addr() -> Option<std::net::SocketAddr> {
    *WORKER_ADDR
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where to reach a listener bound to `addr`: an unspecified address (`0.0.0.0`, `[::]`)
/// becomes the loopback address of the same family (`127.0.0.1`, `[::1]`), so an IPv6-only
/// socket is asked over IPv6; the port is kept.
pub fn reachable(mut addr: std::net::SocketAddr) -> std::net::SocketAddr {
    match addr {
        std::net::SocketAddr::V4(_) if addr.ip().is_unspecified() => {
            addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
        }
        std::net::SocketAddr::V6(_) if addr.ip().is_unspecified() => {
            addr.set_ip(std::net::Ipv6Addr::LOCALHOST.into());
        }
        _ => {}
    }
    addr
}

/// A thread spawner: runs the closure on a new thread, or says why it could not.
type Spawner = dyn FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>;

/// In a supervised child (`AXL_SUPERVISED=1`): reads stdin on a plain thread, which
/// neither the runtime's shutdown nor process exit waits for, keeping each `worker-addr`
/// line the supervisor sends ([`supervised_worker_addr`]). The future resolves at EOF (the
/// supervisor closed it to stop this child, or is gone), and also if the reader ends
/// without saying so. An error when the thread cannot start: the child must exit (and be
/// restarted) rather than serve unsupervised. Never resolves when not supervised.
pub fn supervisor_gone() -> std::io::Result<impl Future<Output = ()> + Send + 'static> {
    let supervised = std::env::var_os(SUPERVISED_ENV).is_some_and(|v| v == "1");
    watch_supervisor(
        supervised,
        Box::new(|work| {
            std::thread::Builder::new()
                .name("axl-supervisor-stdin".into())
                .spawn(work)
                .map(drop)
        }),
    )
}

/// [`supervisor_gone`] with the thread spawner given (tests inject a failing one).
fn watch_supervisor(
    supervised: bool,
    spawn: Box<Spawner>,
) -> std::io::Result<impl Future<Output = ()> + Send + 'static> {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    if supervised {
        spawn(Box::new(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if let Some(addr) = line.strip_prefix(WORKER_ADDR_LINE)
                    && let Ok(addr) = addr.trim().parse()
                {
                    *WORKER_ADDR
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(addr);
                }
            }
            let _ = tx.send(());
        }))
        .map_err(|e| std::io::Error::other(format!("cannot watch the supervisor's pipe: {e}")))?;
    }
    Ok(async move {
        if supervised {
            // A dropped sender (the reader is gone without a word) counts as gone too.
            let _ = rx.await;
        } else {
            std::future::pending::<()>().await;
        }
    })
}

/// Whether `axl serve` with `config` runs as the supervisor: role `all`, `AXL_SUPERVISE`
/// not off, on Unix, and a database two processes can share (not in-memory SQLite).
pub fn supervises(config: &crate::config::ServerConfig) -> bool {
    use crate::config::{Backend, ServerRole};
    let shared = match &config.backend {
        Backend::Sqlite(_) => config.backend.sqlite_file().is_some(),
        Backend::Postgres(_) => true,
    };
    config.role == ServerRole::All && config.supervise && cfg!(unix) && shared
}

/// The worker child's probe address: `AXL_WORKER_BIND`, else a free loopback port the
/// worker picks itself (port 0); the worker then reports where it listens, and the
/// supervisor tells the web child.
pub fn worker_bind(config: &crate::config::ServerConfig) -> std::net::SocketAddr {
    config
        .worker_bind
        .unwrap_or_else(|| std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)))
}

/// The two children of `axl serve --role all`: `serve --role web` on `web` (with
/// `--trusted-header` when given on the command line) and `serve --role worker` on
/// [`worker_bind`]. The worker reports its address, which the web child hears on its stdin;
/// the worker child gets `AXL_WORKER_METRICS_BIND` (or nothing) as its metrics listener.
pub fn children(
    program: PathBuf,
    config: &crate::config::ServerConfig,
    trusted_header: Option<&str>,
    web: std::net::SocketAddr,
) -> Vec<ChildSpec> {
    let os = |s: &str| OsString::from(s);
    let mut web_args = vec![os("serve"), os("--role"), os("web"), os("--bind")];
    web_args.push(web.to_string().into());
    if let Some(name) = trusted_header {
        web_args.extend([os("--trusted-header"), os(name)]);
    }
    let worker_args = vec![
        os("serve"),
        os("--role"),
        os("worker"),
        os("--bind"),
        worker_bind(config).to_string().into(),
    ];
    let (reports, hears) = watch::channel(None);
    vec![
        ChildSpec {
            env: vec![(os("AXL_ROLE"), None)],
            hears: Some(hears),
            ..ChildSpec::new("web", program.clone(), web_args)
        },
        ChildSpec {
            env: vec![
                (os("AXL_ROLE"), None),
                (
                    os("AXL_METRICS_BIND"),
                    config.worker_metrics_bind.map(|a| a.to_string().into()),
                ),
            ],
            reports: Some(reports),
            ..ChildSpec::new("worker", program, worker_args)
        },
    ]
}

/// `axl serve` as the supervisor: binds `config.bind` with the startup listener (`/healthz`
/// 200, `/readyz` 503) while it runs the migrations once, then releases the port and runs
/// the two children until `stop`. The web child binds the address the startup listener
/// got, so `--bind 127.0.0.1:0` names one port throughout.
pub async fn serve_all(
    config: &crate::config::ServerConfig,
    trusted_header: Option<&str>,
    stop: impl Future<Output = ()>,
) -> Result<Outcome, Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let web = listener.local_addr()?;
    let (listener, starting) = crate::http::starting::serve_while_starting(listener)?;
    eprintln!(
        "axl: supervisor: migrating on http://{web} (/healthz ok, /readyz 503), then starting \
         the web process there and the worker process on {}",
        match config.worker_bind {
            Some(addr) => format!("http://{addr}"),
            None => "a free loopback port".to_string(),
        }
    );
    crate::store::run_migrations(&config.backend).await?;
    starting.stop().await?;
    drop(listener);
    let program = std::env::current_exe()?;
    let outcome = run(
        children(program, config, trusted_header, web),
        Policy::default(),
        stop,
        std_sink(),
    )
    .await;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_the_cap_and_resets_after_a_stable_run() {
        let policy = Policy {
            first_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
            ..Policy::default()
        };
        let mut b = Backoff::new(policy);
        let quick = Duration::from_secs(2);
        let waits: Vec<u64> = (0..7).map(|_| b.after_failure(quick).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(b.after_failure(Duration::from_secs(61)).as_secs(), 1);
        assert_eq!(b.after_failure(quick).as_secs(), 2);
    }

    #[test]
    fn reads_the_address_a_child_reports() {
        assert_eq!(
            reported_addr("axl: starting on http://127.0.0.1:41234 (/healthz ok, …)\n"),
            Some("127.0.0.1:41234".into())
        );
        assert_eq!(
            reported_addr("axl: listening on http://[::1]:7421\n"),
            Some("[::1]:7421".into())
        );
        assert_eq!(
            reported_addr("axl: metrics: http://0.0.0.0:9420/metrics"),
            None
        );
        assert_eq!(reported_addr("axl: listening on http://nonsense"), None);
    }

    #[test]
    fn a_watcher_that_cannot_start_is_an_error() {
        let failed = watch_supervisor(
            true,
            Box::new(|_| Err(std::io::Error::other("thread limit reached"))),
        );
        let err = failed
            .err()
            .expect("an error, not a silent unsupervised child");
        assert!(err.to_string().contains("thread limit reached"), "{err}");
    }

    #[tokio::test]
    async fn a_reader_that_ends_without_a_word_means_the_supervisor_is_gone() {
        // The spawner drops the reader unrun: its sender goes with it.
        let gone = watch_supervisor(
            true,
            Box::new(|work| {
                drop(work);
                Ok(())
            }),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), gone)
            .await
            .expect("resolves on a dropped sender");
    }

    #[tokio::test]
    async fn an_unsupervised_process_never_hears_it() {
        let gone = watch_supervisor(false, Box::new(|_| panic!("no thread"))).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), gone)
                .await
                .is_err()
        );
    }

    #[test]
    fn an_unspecified_address_is_reached_on_the_loopback_of_its_family() {
        let at = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
        assert_eq!(reachable(at("0.0.0.0:7421")), at("127.0.0.1:7421"));
        assert_eq!(reachable(at("[::]:7421")), at("[::1]:7421"));
        assert_eq!(reachable(at("10.0.0.5:9")), at("10.0.0.5:9"));
        assert_eq!(reachable(at("[fd00::5]:9")), at("[fd00::5]:9"));
        assert_eq!(reachable(at("127.0.0.1:1")), at("127.0.0.1:1"));
    }

    #[test]
    fn exit_codes() {
        assert_eq!(Outcome::Stopped.exit_code(), 0);
        let gave_up = Outcome::GaveUp {
            child: "web",
            failures: 5,
        };
        assert_eq!(gave_up.exit_code(), 1);
    }
}
