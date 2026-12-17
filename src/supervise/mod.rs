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

/// One child process.
#[derive(Debug, Clone)]
pub struct ChildSpec {
    /// `web` or `worker`: the line prefix and the name in the supervisor's log.
    pub name: &'static str,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Variables set (`Some`) or removed (`None`) on top of the supervisor's environment.
    pub env: Vec<(OsString, Option<OsString>)>,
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
            // `_stdin` stays open while the child runs (`Child::wait` would close it).
            Ok((mut child, _stdin)) => {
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

/// Starts `spec`'s process with its output going through `sink`; its stdin is returned to be
/// held for as long as it runs.
fn spawn(
    spec: &ChildSpec,
    sink: &Sink,
) -> std::io::Result<(Child, Option<tokio::process::ChildStdin>)> {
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
        tokio::spawn(copy_lines(out, prefix.clone(), Stream::Out, sink.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(copy_lines(err, prefix, Stream::Err, sink.clone()));
    }
    // Held by the caller, not left in the `Child`: `Child::wait` closes the stdin it holds,
    // and a supervised child stops at EOF. It closes when the child exited, and when this
    // process dies.
    let stdin = child.stdin.take();
    Ok((child, stdin))
}

async fn copy_lines(from: impl AsyncRead + Unpin, prefix: String, stream: Stream, sink: Sink) {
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

/// In a supervised child: resolves when stdin reaches EOF (the supervisor is gone, or
/// closed it). Never resolves when the process is not supervised.
pub async fn supervisor_gone() {
    if std::env::var_os(SUPERVISED_ENV).is_none_or(|v| v != "1") {
        return std::future::pending().await;
    }
    use tokio::io::AsyncReadExt;
    let mut stdin = tokio::io::stdin();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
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
    fn exit_codes() {
        assert_eq!(Outcome::Stopped.exit_code(), 0);
        let gave_up = Outcome::GaveUp {
            child: "web",
            failures: 5,
        };
        assert_eq!(gave_up.exit_code(), 1);
    }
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

/// The worker child's probe address: `AXL_WORKER_BIND`, else loopback on the port after
/// `bind`'s, else (that port taken, or `bind` on port 0) a free loopback port.
pub fn worker_bind(config: &crate::config::ServerConfig) -> std::io::Result<std::net::SocketAddr> {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    if let Some(addr) = config.worker_bind {
        return Ok(addr);
    }
    let next = config
        .bind
        .port()
        .checked_add(1)
        .filter(|_| config.bind.port() != 0);
    if let Some(port) = next {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        if TcpListener::bind(addr).is_ok() {
            return Ok(addr);
        }
        eprintln!("axl: supervisor: {addr} is taken; the worker listens on a free port instead");
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()
}

/// The two children of `axl serve --role all`: `serve --role web` on `config.bind` (with
/// `--trusted-header` when given on the command line) and `serve --role worker` on
/// `worker`. The web child learns the worker's address; the worker child gets
/// `AXL_WORKER_METRICS_BIND` (or nothing) as its metrics listener.
pub fn children(
    program: PathBuf,
    config: &crate::config::ServerConfig,
    trusted_header: Option<&str>,
    worker: std::net::SocketAddr,
) -> Vec<ChildSpec> {
    let os = |s: &str| OsString::from(s);
    let mut web_args = vec![os("serve"), os("--role"), os("web"), os("--bind")];
    web_args.push(config.bind.to_string().into());
    if let Some(name) = trusted_header {
        web_args.extend([os("--trusted-header"), os(name)]);
    }
    let worker_args = vec![
        os("serve"),
        os("--role"),
        os("worker"),
        os("--bind"),
        worker.to_string().into(),
    ];
    vec![
        ChildSpec {
            name: "web",
            program: program.clone(),
            args: web_args,
            env: vec![
                (os("AXL_ROLE"), None),
                (os("AXL_SUPERVISED_WORKER"), Some(worker.to_string().into())),
            ],
        },
        ChildSpec {
            name: "worker",
            program,
            args: worker_args,
            env: vec![
                (os("AXL_ROLE"), None),
                (os("AXL_SUPERVISED_WORKER"), None),
                (
                    os("AXL_METRICS_BIND"),
                    config.worker_metrics_bind.map(|a| a.to_string().into()),
                ),
            ],
        },
    ]
}

/// `axl serve` as the supervisor: binds `config.bind` with the startup listener (`/healthz`
/// 200, `/readyz` 503) while it runs the migrations once, then releases the port and runs
/// the two children until `stop`.
pub async fn serve_all(
    config: &crate::config::ServerConfig,
    trusted_header: Option<&str>,
    stop: impl Future<Output = ()>,
) -> Result<Outcome, Box<dyn std::error::Error>> {
    let worker = worker_bind(config)?;
    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let (listener, starting) = crate::http::starting::serve_while_starting(listener)?;
    eprintln!(
        "axl: supervisor: migrating on http://{} (/healthz ok, /readyz 503), then starting the \
         web process there and the worker process on http://{worker}",
        listener.local_addr()?
    );
    crate::store::run_migrations(&config.backend).await?;
    starting.stop().await?;
    drop(listener);
    let program = std::env::current_exe()?;
    let outcome = run(
        children(program, config, trusted_header, worker),
        Policy::default(),
        stop,
        std_sink(),
    )
    .await;
    Ok(outcome)
}
