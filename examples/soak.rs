//! Load and soak harness for Axle. Not part of `axl`; a development tool.
//!
//! ```sh
//! cargo build --release --bin axl
//! cargo run --release --example soak -- --backend sqlite --ladder 10,50,100 --step-secs 120
//! cargo run --release --example soak -- --backend postgres \
//!     --pg-url postgres://postgres:x@localhost:55435/postgres --ladder 10,50 --step-secs 120
//! ```
//!
//! Every step (in the default local mode) starts its own throwaway `axl serve` (built from this tree) on a free loopback
//! port with a fresh database: a temp SQLite file, or a new database on the given (loopback
//! only) Postgres that is dropped afterwards. It never talks to any other server. The server
//! is killed when the step ends, on Ctrl-C or SIGTERM, on a panic, and (through a watchdog
//! process) when this harness is killed outright.
//!
//! Each simulated agent registers like a bridge, heartbeats with a wake channel, holds an
//! MCP Streamable HTTP session and a `/v1/events` stream, and loops with jitter over
//! `whoami`, `fetch_inbox`, `ack_messages`, `send_message` and the task lifecycle
//! (`task_create` → `task_claim` → `task_renew` → `task_complete`). New-task bursts and
//! `work.autonomy` (set through the web UI's settings form) add background load. Each step
//! writes `<out>/<label>.json` and `<label>.md`; the run writes `summary.json` and
//! `summary.md`. The server runs with a metrics listener, scraped at the start and end of
//! each step and every minute: each report breaks the server's store time down by `Store`
//! method (from `axl_store_query_seconds`) and shows the pool, table-size and WAL gauges. See "Load and soak test" in `CONTRIBUTING.md`, and "Supported scale" in
//! `docs/configuration.md` for the measured numbers.
//!
//! Remote mode (`--target-url`) drives a staging server that is already running, such as one
//! in a cluster, with the token from `AXL_SOAK_TOKEN`: it starts no server and creates no
//! database, and each step registers fresh projects and sessions under names unique to the
//! run and step. A guard refuses the production host and any host that is not loopback,
//! in-cluster (`*.svc`, `*.svc.cluster.local`) or named with `--staging-host`, and every
//! non-loopback target needs `--staging`. Server memory and descriptors come from the
//! target's own `/metrics` (`--metrics-url`), Postgres connections from `--pg-stat-url`.
//! `Dockerfile.soak` packages this example; `deploy/soak/job.yaml` runs it as a Job.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use futures_util::StreamExt;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tokio::process::{Child, Command};

use axle::bridge::sse::SseParser;

/// The live server's port; the harness refuses to bind its throwaway server there.
const LIVE_PORT: u16 = 7420;
/// How long one call may take before it counts as a timeout.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How often server RSS, fds and Postgres connections are sampled.
const SAMPLE_EVERY: Duration = Duration::from_secs(5);
/// The bound on every call outside the measured ones: setup, settings, samples, diagnostics.
const DIAG_TIMEOUT: Duration = Duration::from_secs(10);
/// The bridge's heartbeat interval.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Hosts remote mode never drives, whatever the flags say: production.
const PROD_HOSTS: &[&str] = &["axle.cac-1.reyem.tech"];
/// The environment variable remote mode reads its bearer token from.
const TOKEN_ENV: &str = "AXL_SOAK_TOKEN";
/// The environment variable `--pg-stat-url` falls back to (it can hold a password).
const PG_STAT_ENV: &str = "AXL_SOAK_PG_STAT_URL";

#[derive(Parser, Clone, Debug)]
#[command(about = "Load and soak test a throwaway axl server, or a staging one (--target-url)")]
struct Args {
    /// `sqlite` or `postgres`.
    #[arg(long, default_value = "sqlite")]
    backend: String,
    /// Postgres admin URL (loopback only); each step creates and drops its own database.
    #[arg(long)]
    pg_url: Option<String>,
    /// Agent counts to step through, e.g. `10,50,100,250,500`.
    #[arg(long, value_delimiter = ',')]
    ladder: Vec<usize>,
    /// Measured seconds per ladder step (after setup).
    #[arg(long, default_value_t = 300)]
    step_secs: u64,
    /// After the ladder, soak this many seconds at the highest N that met the target (or at
    /// `--agents` without a ladder).
    #[arg(long)]
    soak_secs: Option<u64>,
    /// Agent count for a soak without a ladder.
    #[arg(long)]
    agents: Option<usize>,
    /// Simulated agents per project.
    #[arg(long, default_value_t = 10)]
    agents_per_project: usize,
    /// Mean think time between one agent's calls, in milliseconds (jittered ±50%).
    #[arg(long, default_value_t = 2000)]
    think_ms: u64,
    /// Seconds between new-task fan-out bursts.
    #[arg(long, default_value_t = 30)]
    burst_every_secs: u64,
    /// Tasks per burst.
    #[arg(long, default_value_t = 5)]
    burst_size: usize,
    /// Output directory.
    #[arg(long, default_value = "soak-out")]
    out: PathBuf,
    /// The `axl` binary; defaults to `axl` next to this example's target directory.
    #[arg(long)]
    axl_bin: Option<PathBuf>,
    /// Load-generator worker threads; defaults to half the cores (at most 4).
    #[arg(long)]
    workers: Option<usize>,
    /// Target: overall p95 latency in milliseconds.
    #[arg(long, default_value_t = 200.0)]
    target_p95_ms: f64,
    /// Target: wake lag p95 in milliseconds.
    #[arg(long, default_value_t = 2000.0)]
    target_wake_p95_ms: f64,
    /// Target: RSS growth over the step, in percent.
    #[arg(long, default_value_t = 5.0)]
    target_rss_slope_pct: f64,
    /// Seconds between `/metrics` scrapes during a step (besides its start and end). The
    /// per-interval store tables report rates per minute of each interval.
    #[arg(long, default_value_t = 60)]
    scrape_secs: u64,
    /// Judge RSS growth only for windows at least this long (shorter ones are warm-up).
    #[arg(long, default_value_t = 600)]
    rss_judge_secs: u64,
    /// Remote mode: drive the Axle server already running at this base URL (for example
    /// `http://axle.axle-soak.svc:7420`) instead of starting one. The token comes from
    /// `AXL_SOAK_TOKEN`. No server is started and no database is created.
    #[arg(long)]
    target_url: Option<String>,
    /// Confirms that a non-loopback `--target-url`, `--metrics-url` or `--pg-stat-url` is a
    /// staging server. Required for every non-loopback target.
    #[arg(long)]
    staging: bool,
    /// Remote mode: an extra host name accepted as staging (exact match, repeatable), besides
    /// loopback, `*.svc` and `*.svc.cluster.local`. The production host is always refused.
    #[arg(long)]
    staging_host: Vec<String>,
    /// Remote mode: the target's `/metrics` URL (its `AXL_METRICS_BIND` listener, for example
    /// `http://axle-metrics.axle-soak.svc:9420/metrics`), for server memory, descriptors and
    /// the store profile.
    #[arg(long)]
    metrics_url: Option<String>,
    /// Remote mode: a Postgres URL on the target's database, to count its connections in
    /// `pg_stat_activity`. Falls back to `AXL_SOAK_PG_STAT_URL`.
    #[arg(long)]
    pg_stat_url: Option<String>,
}

impl Args {
    /// `remote`, or the local backend.
    fn mode(&self) -> &str {
        if self.target_url.is_some() {
            "remote"
        } else {
            &self.backend
        }
    }
}

// ------------------------------------------------------------------ target guard

/// Whether remote mode may drive `url`: never the production host; loopback freely; an
/// in-cluster service (`*.svc`, `*.svc.cluster.local`) or a `staging_hosts` entry only with
/// `staging` set. Any other host is refused. `Ok` holds the host.
fn check_target(
    what: &str,
    url: &str,
    staging: bool,
    staging_hosts: &[String],
) -> Result<String, String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("{what}: not a URL: {e}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("{what}: the URL has no host"))?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(format!("{what}: the URL has no host"));
    }
    if PROD_HOSTS.contains(&host.as_str()) {
        return Err(format!("{what}: refusing {host}: it is production"));
    }
    if is_loopback(&host) {
        return Ok(host);
    }
    let in_cluster = host.ends_with(".svc") || host.ends_with(".svc.cluster.local");
    let named = staging_hosts
        .iter()
        .any(|h| h.trim_end_matches('.').eq_ignore_ascii_case(&host));
    if !in_cluster && !named {
        return Err(format!(
            "{what}: refusing {host}: only loopback, *.svc, *.svc.cluster.local or a \
             --staging-host is accepted"
        ));
    }
    if !staging {
        return Err(format!(
            "{what}: {host} is not loopback; pass --staging to confirm it is a staging server"
        ));
    }
    Ok(host)
}

// ------------------------------------------------------------------ cleanup

/// The running server's pid (0: none), for the panic hook and the signal handler.
static SERVER_PID: AtomicI32 = AtomicI32::new(0);
/// The Postgres database to drop on an interrupted run, with its admin URL.
static PG_CLEANUP: Mutex<Option<(String, String)>> = Mutex::new(None);

fn kill_server() {
    let pid = SERVER_PID.swap(0, Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: plain kill(2) on a pid this process spawned.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

fn raise_nofile() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit/setrlimit with a valid pointer.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
            let want = lim.rlim_max.min(65_536);
            if lim.rlim_cur < want {
                lim.rlim_cur = want;
                libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
            }
        }
    }
}

// ------------------------------------------------------------------ stats

#[derive(Default)]
struct OpStats {
    lat_us: Vec<u32>,
    ok: u64,
    refused: u64,
    errors: u64,
    timeouts: u64,
    samples: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Ok,
    Refused,
    Error,
    Timeout,
}

/// One minute of the timeline: every call's latency in microseconds, and how many failed.
type Minute = (Vec<u32>, u64);

#[derive(Default)]
struct Stats {
    ops: Mutex<HashMap<&'static str, OpStats>>,
    /// Every call's latency and whether it failed, per minute since `reset`.
    minutes: Mutex<(Option<Instant>, Vec<Minute>)>,
}

impl Stats {
    /// Forgets everything recorded so far and starts the timeline now.
    fn reset(&self) {
        *self.ops.lock().unwrap() = HashMap::new();
        *self.minutes.lock().unwrap() = (Some(Instant::now()), Vec::new());
    }

    fn record(&self, op: &'static str, took: Duration, outcome: Outcome, detail: Option<&str>) {
        {
            let mut m = self.minutes.lock().unwrap();
            if let Some(t0) = m.0 {
                let i = (t0.elapsed().as_secs() / 60) as usize;
                if m.1.len() <= i {
                    m.1.resize_with(i + 1, Default::default);
                }
                m.1[i]
                    .0
                    .push(took.as_micros().min(u128::from(u32::MAX)) as u32);
                if matches!(outcome, Outcome::Error | Outcome::Timeout) {
                    m.1[i].1 += 1;
                }
            }
        }
        let mut ops = self.ops.lock().unwrap();
        let s = ops.entry(op).or_default();
        s.lat_us
            .push(took.as_micros().min(u128::from(u32::MAX)) as u32);
        match outcome {
            Outcome::Ok => s.ok += 1,
            Outcome::Refused => s.refused += 1,
            Outcome::Error => s.errors += 1,
            Outcome::Timeout => s.timeouts += 1,
        }
        if outcome != Outcome::Ok
            && s.samples.len() < 5
            && let Some(d) = detail
        {
            let d: String = d.chars().take(200).collect();
            if !s.samples.contains(&d) {
                s.samples.push(d);
            }
        }
    }
}

fn pct(sorted: &[u32], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1] as f64 / 1000.0
}

fn dist(mut v: Vec<u32>) -> Value {
    v.sort_unstable();
    json!({
        "count": v.len(),
        "p50_ms": round(pct(&v, 50.0)),
        "p95_ms": round(pct(&v, 95.0)),
        "p99_ms": round(pct(&v, 99.0)),
        "max_ms": round(v.last().map_or(0.0, |m| *m as f64 / 1000.0)),
    })
}

fn round(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// When an event was started (a task created, a message sent) and when its SSE frame came.
#[derive(Default)]
struct Lags {
    started: HashMap<String, Instant>,
    /// Frames that arrived before their call returned: when, and how to classify them once
    /// the call's start time is known.
    early: HashMap<String, Vec<(Instant, Classify)>>,
    wake: Vec<u32>,
    wake_deferred: Vec<u32>,
    event: Vec<u32>,
}

/// Classifies a frame by its event's start time.
type Classify = Box<dyn FnOnce(Instant) -> LagKind + Send>;

#[derive(Clone, Copy)]
enum LagKind {
    /// A new-task wake the router should have sent at once.
    Wake,
    /// A new-task wake held back by the per-session caps or a busy turn.
    WakeDeferred,
    /// A `MessageCreated` frame.
    Event,
}

impl Lags {
    fn push(&mut self, kind: LagKind, d: Duration) {
        let us = d.as_micros().min(u128::from(u32::MAX)) as u32;
        match kind {
            LagKind::Wake => self.wake.push(us),
            LagKind::WakeDeferred => self.wake_deferred.push(us),
            LagKind::Event => self.event.push(us),
        }
    }

    fn start(&mut self, id: &str, at: Instant) {
        if let Some(arrived) = self.early.remove(id) {
            for (t, classify) in arrived {
                self.push(classify(at), t.saturating_duration_since(at));
            }
        }
        self.started.insert(id.to_string(), at);
        if self.started.len() > 200_000 {
            let cutoff = Instant::now() - Duration::from_secs(600);
            self.started.retain(|_, t| *t > cutoff);
        }
    }

    fn arrive(&mut self, id: &str, at: Instant, classify: Classify) {
        match self.started.get(id) {
            Some(t0) => {
                let k = classify(*t0);
                self.push(k, at.saturating_duration_since(*t0));
            }
            // The frame beat the call's response: settle it, against the call's start time,
            // when the call returns.
            None => self
                .early
                .entry(id.to_string())
                .or_default()
                .push((at, classify)),
        }
    }
}

// ------------------------------------------------------------------ server

struct Server {
    child: Child,
    watchdog: Option<Child>,
    pid: i32,
    base: String,
    /// `http://127.0.0.1:<port>/metrics` on the server's metrics listener.
    metrics: String,
    /// The SQLite write-ahead log file (`None` on Postgres).
    wal: Option<PathBuf>,
    token: String,
    log: PathBuf,
    home: PathBuf,
    db_name: Option<String>,
    admin_url: Option<String>,
}

fn axl_bin(args: &Args) -> Result<PathBuf, String> {
    if let Some(p) = &args.axl_bin {
        return Ok(p.clone());
    }
    // target/<profile>/examples/soak → target/<profile>/axl
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let bin = exe
        .parent()
        .and_then(Path::parent)
        .map(|d| d.join("axl"))
        .ok_or("cannot find the target directory")?;
    if bin.exists() {
        Ok(bin)
    } else {
        Err(format!(
            "{} is missing: run `cargo build --release --bin axl` first, or pass --axl-bin",
            bin.display()
        ))
    }
}

fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h == "localhost"
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn free_port() -> Result<u16, String> {
    for _ in 0..10 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        if port != LIVE_PORT {
            return Ok(port);
        }
    }
    Err("no free port".into())
}

fn rand_hex() -> String {
    uuid::Uuid::now_v7().simple().to_string()[20..].to_string()
}

impl Server {
    async fn start(args: &Args, label: &str) -> Result<Server, String> {
        let bin = axl_bin(args)?;
        let home = std::env::temp_dir().join(format!("axl-soak-{}", rand_hex()));
        std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        let (db_url, db_name, admin_url) = match args.backend.as_str() {
            "sqlite" => (
                format!("sqlite://{}", home.join("axl.db").display()),
                None,
                None,
            ),
            "postgres" => {
                let admin = args
                    .pg_url
                    .clone()
                    .ok_or("--pg-url is required for postgres")?;
                let mut url = url::Url::parse(&admin).map_err(|e| format!("--pg-url: {e}"))?;
                if !url.host_str().is_some_and(is_loopback) {
                    return Err("refusing a non-loopback --pg-url".into());
                }
                let name = format!("axl_soak_{}", rand_hex());
                let pool = pg_admin(&admin).await?;
                sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                    .execute(&pool)
                    .await
                    .map_err(|e| format!("create database: {e}"))?;
                pool.close().await;
                *PG_CLEANUP.lock().unwrap() = Some((admin.clone(), name.clone()));
                url.set_path(&format!("/{name}"));
                (url.to_string(), Some(name), Some(admin))
            }
            other => return Err(format!("unknown backend {other}")),
        };
        let port = free_port()?;
        let base = format!("http://127.0.0.1:{port}");
        let mut metrics_port = free_port()?;
        while metrics_port == port {
            metrics_port = free_port()?;
        }
        let metrics = format!("http://127.0.0.1:{metrics_port}/metrics");
        let wal = (args.backend == "sqlite").then(|| home.join("axl.db-wal"));
        let env = |c: &mut Command| {
            c.env_clear()
                .env("PATH", std::env::var("PATH").unwrap_or_default())
                .env("HOME", &home)
                .env("DATABASE_URL", &db_url)
                .env("AXL_BIND", format!("127.0.0.1:{port}"))
                .env("AXL_METRICS_BIND", format!("127.0.0.1:{metrics_port}"))
                .env("AXL_UI_AUTH", "none")
                // One token stands in for every simulated machine, so the per-token limit
                // (20/s by default) is lifted; it is not what this test measures.
                .env("AXL_RATE_LIMIT_PER_SEC", "1000000")
                .env("AXL_RATE_LIMIT_BURST", "1000000");
        };
        let mut tc = Command::new(&bin);
        env(&mut tc);
        tc.args(["token", "create", "--label", "soak"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // It migrates a new database first, so it gets longer than a diagnostic.
        let out = tokio::time::timeout(Duration::from_secs(60), tc.output())
            .await
            .map_err(|_| "axl token create timed out".to_string())?
            .map_err(|e| format!("axl token create: {e}"))?;
        if !out.status.success() {
            return Err("axl token create failed".into());
        }
        let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let log = args.out.join(format!("{label}-server.log"));
        let logf = std::fs::File::create(&log).map_err(|e| e.to_string())?;
        let mut sc = Command::new(&bin);
        env(&mut sc);
        let child = sc
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(logf.try_clone().map_err(|e| e.to_string())?)
            .stderr(logf)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("axl serve: {e}"))?;
        let pid = child.id().ok_or("server exited at once")? as i32;
        SERVER_PID.store(pid, Ordering::SeqCst);
        // Kills the server if this harness dies without cleaning up (SIGKILL).
        let watchdog = Command::new("/bin/sh")
            .args([
                "-c",
                "while kill -0 \"$1\" 2>/dev/null && kill -0 \"$2\" 2>/dev/null; do sleep 1; done; \
                 kill -0 \"$1\" 2>/dev/null || kill -9 \"$2\" 2>/dev/null",
                "soak-watchdog",
                &std::process::id().to_string(),
                &pid.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok();
        let mut server = Server {
            child,
            watchdog,
            pid,
            base,
            metrics,
            wal,
            token,
            log,
            home,
            db_name,
            admin_url,
        };
        let http = reqwest::Client::new();
        let ready = Instant::now();
        loop {
            if let Ok(r) = http
                .get(format!("{}/readyz", server.base))
                .timeout(Duration::from_secs(2))
                .send()
                .await
                && r.status().is_success()
            {
                break;
            }
            if ready.elapsed() > Duration::from_secs(60)
                || server.child.try_wait().ok().flatten().is_some()
            {
                server.stop().await;
                return Err("server did not become ready (see its log)".into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(server)
    }

    async fn stop(&mut self) {
        SERVER_PID.store(0, Ordering::SeqCst);
        let _ = self.child.kill().await;
        if let Some(w) = &mut self.watchdog {
            let _ = w.kill().await;
        }
        let _ = std::fs::remove_dir_all(&self.home);
        if let (Some(admin), Some(name)) = (&self.admin_url, &self.db_name) {
            if let Ok(pool) = pg_admin(admin).await {
                let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
                )))
                .execute(&pool)
                .await;
                pool.close().await;
            }
            *PG_CLEANUP.lock().unwrap() = None;
        }
    }
}

impl Target {
    /// Sets `key` to `value` in the owner's defaults, through the web UI's settings form.
    async fn set_setting(&self, key: &str, value: &str) -> Result<(), String> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DIAG_TIMEOUT)
            .build()
            .map_err(|e| e.to_string())?;
        let page = http
            .get(format!("{}/ui/settings", self.base))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let cookie = page
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|v| v.split(';').next())
            .collect::<Vec<_>>()
            .join("; ");
        let html = page.text().await.map_err(|e| e.to_string())?;
        let csrf = html
            .split("name=\"csrf-token\" content=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .ok_or("no CSRF token on the settings page")?
            .to_string();
        let body = serde_urlencoded::to_string([
            ("csrf", csrf.as_str()),
            ("scope", "user"),
            ("key", key),
            ("value", value),
        ])
        .map_err(|e| e.to_string())?;
        let r = http
            .post(format!("{}/ui/settings/set", self.base))
            .header(reqwest::header::COOKIE, cookie)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !(r.status().is_success() || r.status().is_redirection()) {
            return Err(format!("setting {key}: HTTP {}", r.status()));
        }
        // Read it back through the API: a 303 alone does not prove it was saved.
        let got = self.settings().await?;
        if !setting_matches(&got, key, value) {
            return Err(format!(
                "setting {key} did not stick: {}",
                got["settings"][key]["value"]
            ));
        }
        Ok(())
    }
}

async fn pg_admin(url: &str) -> Result<sqlx::PgPool, String> {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .map_err(|e| format!("connect to Postgres: {e}"))
}

/// What a step drives: a server this harness started, or a remote one.
#[derive(Clone)]
struct Target {
    base: String,
    token: String,
    /// The server's `/metrics` URL, if it has one.
    metrics: Option<String>,
    /// The local server's pid (sampled with `ps` and `lsof`); `None` for a remote target,
    /// whose memory and descriptors come from its `/metrics`.
    pid: Option<i32>,
    /// The SQLite write-ahead log file of a local server.
    wal: Option<PathBuf>,
    /// A Postgres URL and the database whose `pg_stat_activity` connections are counted
    /// (`None`: the URL's own database).
    pg_stat: Option<(String, Option<String>)>,
    /// Part of every project key and host name, unique per run and step in remote mode
    /// (empty locally, where each step has a fresh database).
    ns: String,
    remote: bool,
}

const SETTINGS: [(&str, &str); 3] = [
    ("work.wake_on_new_task", "true"),
    ("work.autonomy", "pickup"),
    ("work.autonomy_idle_minutes", "5"),
];

impl Target {
    fn local(server: &Server) -> Target {
        Target {
            base: server.base.clone(),
            token: server.token.clone(),
            metrics: Some(server.metrics.clone()),
            pid: Some(server.pid),
            wal: server.wal.clone(),
            pg_stat: server
                .admin_url
                .clone()
                .zip(server.db_name.clone())
                .map(|(u, d)| (u, Some(d))),
            ns: String::new(),
            remote: false,
        }
    }

    /// The settings the load depends on: set through the web UI on a local server; a remote
    /// one must already have them (agents cannot write settings), unless its web UI is open
    /// (`AXL_UI_AUTH=none`).
    async fn ensure_settings(&self) -> Result<(), String> {
        if self.remote {
            let got = self.settings().await?;
            let missing: Vec<_> = SETTINGS
                .iter()
                .filter(|(k, v)| !setting_matches(&got, k, v))
                .collect();
            if missing.is_empty() {
                return Ok(());
            }
            for (k, v) in &missing {
                if self.set_setting(k, v).await.is_err() {
                    return Err(format!(
                        "the target's settings are not ready and its web UI did not take them: \
                         set {} in the owner's settings on the staging server first",
                        missing
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
            return Ok(());
        }
        for (k, v) in SETTINGS {
            self.set_setting(k, v).await?;
        }
        Ok(())
    }

    /// `GET /v1/settings`: the effective settings for this token.
    async fn settings(&self) -> Result<Value, String> {
        let http = reqwest::Client::builder()
            .timeout(DIAG_TIMEOUT)
            .build()
            .map_err(|e| e.to_string())?;
        let r = http
            .get(format!("{}/v1/settings", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| format!("GET /v1/settings: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("GET /v1/settings: HTTP {}", r.status()));
        }
        r.json().await.map_err(|e| e.to_string())
    }
}

/// Whether the `/v1/settings` answer holds `key` = `value` (`value` as JSON, else a string).
fn setting_matches(got: &Value, key: &str, value: &str) -> bool {
    let want: Value = serde_json::from_str(value).unwrap_or(Value::String(value.into()));
    got["settings"][key]["value"] == want
}

#[derive(Default, Clone, serde::Serialize)]
struct Sample {
    t_s: f64,
    rss_kb: u64,
    /// The server's CPU use as `ps` reports it (100 = one core).
    cpu_pct: Option<f64>,
    fds: u64,
    /// Open sockets (a local server only: `lsof`).
    sockets: Option<u64>,
    pg_conns: Option<i64>,
    /// The SQLite WAL file's size (SQLite only).
    wal_bytes: Option<u64>,
}

async fn sample(
    target: &Target,
    http: &reqwest::Client,
    t0: Instant,
    pg: Option<&(sqlx::PgPool, Option<String>)>,
) -> Sample {
    let mut s = Sample {
        t_s: t0.elapsed().as_secs_f64(),
        wal_bytes: target
            .wal
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len()),
        ..Default::default()
    };
    if let Some(pg) = pg {
        s.pg_conns = pg_conns(pg).await;
    }
    let Some(pid) = target.pid else {
        // A remote server: its own process gauges, from its metrics listener.
        if let Some(url) = &target.metrics
            && let Ok(m) = scrape(http, url, t0).await
        {
            s.rss_kb = m.rss_bytes.map_or(0, |b| (b / 1024.0) as u64);
            s.fds = m.open_fds.map_or(0, |n| n as u64);
            s.wal_bytes = m.wal_bytes.map(|b| b as u64);
        }
        return s;
    };
    // Each probe is bounded (a stuck `lsof` is killed), so sampling cannot stall a step.
    let run = |cmd: &str, args: &[&str]| {
        let mut c = Command::new(cmd);
        c.args(args).kill_on_drop(true);
        async move {
            tokio::time::timeout(DIAG_TIMEOUT, c.output())
                .await
                .ok()?
                .ok()
        }
    };
    let pid_s = pid.to_string();
    if let Some(o) = run("ps", &["-o", "rss=,%cpu=", "-p", &pid_s]).await {
        let text = String::from_utf8_lossy(&o.stdout);
        let mut cols = text.split_whitespace();
        s.rss_kb = cols.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        s.cpu_pct = cols.next().and_then(|v| v.replace(',', ".").parse().ok());
    }
    if let Some(o) = run("lsof", &["-nP", "-p", &pid_s]).await {
        let text = String::from_utf8_lossy(&o.stdout);
        let lines: Vec<&str> = text.lines().skip(1).collect();
        s.fds = lines.len() as u64;
        s.sockets = Some(
            lines
                .iter()
                .filter(|l| l.contains("TCP") || l.contains("UDP") || l.contains(" unix "))
                .count() as u64,
        );
    }
    s
}

/// Connections to the database in `pg_stat_activity`, this probe's own excluded.
async fn pg_conns((pool, db): &(sqlx::PgPool, Option<String>)) -> Option<i64> {
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = coalesce($1, current_database()) AND pid <> pg_backend_pid()",
    )
    .bind(db.as_deref())
    .fetch_one(pool);
    tokio::time::timeout(DIAG_TIMEOUT, count)
        .await
        .ok()
        .and_then(Result::ok)
}

// ------------------------------------------------------------------ agents

type Mcp = RunningService<RoleClient, ClientConfig>;

struct Shared {
    base: String,
    /// See `Target::ns`.
    ns: String,
    token: String,
    http: reqwest::Client,
    stats: Stats,
    lags: Mutex<Lags>,
    labels: Mutex<Vec<(usize, String)>>,
    think: Duration,
    stop: AtomicBool,
    sse_reconnects: AtomicU64,
    /// `Lagged` frames (a stream overflowed the server's broadcast buffer) and the events
    /// they say were dropped: frames the lag numbers never saw.
    lagged_frames: AtomicU64,
    lagged_events: AtomicU64,
    tasks_done: AtomicU64,
    /// Calls started and not yet finished (or timed out).
    inflight: AtomicU64,
    wake_triggers: Mutex<HashMap<String, u64>>,
}

struct Agent {
    idx: usize,
    session: String,
    mcp: Mcp,
    label: String,
    rng: Mutex<u64>,
    /// Busy while it handles a wake (reported to the server as a busy turn).
    busy: AtomicBool,
    wakes: Mutex<WakeHistory>,
}

#[derive(Default, Clone)]
struct WakeHistory {
    arrivals: VecDeque<Instant>,
    busy_spans: VecDeque<(Instant, Instant)>,
}

impl WakeHistory {
    /// Whether the router would have sent a wake for an event at `t0` at once: no wake in
    /// the minute before, fewer than 30 in the hour, and not busy then.
    fn immediate(&self, t0: Instant) -> bool {
        let minute = Duration::from_secs(61);
        let hour = Duration::from_secs(3600);
        let last_minute = self
            .arrivals
            .iter()
            .any(|a| *a <= t0 && t0.saturating_duration_since(*a) < minute);
        let in_hour = self
            .arrivals
            .iter()
            .filter(|a| **a <= t0 && t0.saturating_duration_since(**a) < hour)
            .count();
        let busy = self
            .busy_spans
            .iter()
            .any(|(s, e)| *s <= t0 && t0 <= *e + Duration::from_secs(6));
        !last_minute && in_hour < 30 && !busy
    }
}

fn next_rand(state: &Mutex<u64>) -> u64 {
    let mut s = state.lock().unwrap();
    *s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn project_key(ns: &str, p: usize) -> String {
    if ns.is_empty() {
        format!("github.com/axl-soak/team-{p}")
    } else {
        format!("github.com/axl-soak/{ns}-team-{p}")
    }
}

fn host_name(ns: &str, idx: usize) -> String {
    if ns.is_empty() {
        format!("soak-{idx}")
    } else {
        format!("soak-{ns}-{idx}")
    }
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

impl Shared {
    fn refusal(text: &str) -> bool {
        [
            "already owned",
            "the task is done",
            "the task is cancelled",
            "not the owner",
            "lease lost",
            "no open task",
        ]
        .iter()
        .any(|p| text.contains(p))
    }

    /// One MCP tool call, timed and classified. `Some(json)` on success.
    async fn call(&self, a: &Agent, op: &'static str, args: Value) -> Option<Value> {
        // Once the step ends no new call starts; the ones in flight are drained and counted.
        let _inflight = self.start_call()?;
        let params = CallToolRequestParams::new(op)
            .with_arguments(args.as_object().cloned().unwrap_or_default());
        let t = Instant::now();
        let r = tokio::time::timeout(CALL_TIMEOUT, a.mcp.call_tool(params)).await;
        let took = t.elapsed();
        match r {
            Err(_) => {
                self.stats
                    .record(op, took, Outcome::Timeout, Some("timeout"));
                None
            }
            Ok(Err(e)) => {
                self.stats
                    .record(op, took, Outcome::Error, Some(&e.to_string()));
                None
            }
            Ok(Ok(res)) => {
                let text = res
                    .content
                    .iter()
                    .filter_map(|c| c.as_text().map(|t| t.text.clone()))
                    .collect::<Vec<_>>()
                    .join("\n");
                if res.is_error == Some(true) {
                    let o = if Self::refusal(&text) {
                        Outcome::Refused
                    } else {
                        Outcome::Error
                    };
                    self.stats.record(op, took, o, Some(&text));
                    None
                } else {
                    self.stats.record(op, took, Outcome::Ok, None);
                    serde_json::from_str(&text).ok().or(Some(Value::Null))
                }
            }
        }
    }

    /// One `/v1` POST, timed.
    async fn post(&self, op: &'static str, path: &str, body: Value) -> bool {
        let Some(_inflight) = self.start_call() else {
            return false;
        };
        let t = Instant::now();
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .timeout(CALL_TIMEOUT)
            .send()
            .await;
        let took = t.elapsed();
        match r {
            Ok(r) if r.status().is_success() => {
                self.stats.record(op, took, Outcome::Ok, None);
                true
            }
            Ok(r) => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                let o = if status.as_u16() == 404 && op == "http:wake_result" {
                    Outcome::Refused
                } else {
                    Outcome::Error
                };
                self.stats
                    .record(op, took, o, Some(&format!("{status}: {text}")));
                false
            }
            Err(e) if e.is_timeout() => {
                self.stats
                    .record(op, took, Outcome::Timeout, Some("timeout"));
                false
            }
            Err(e) => {
                self.stats
                    .record(op, took, Outcome::Error, Some(&e.to_string()));
                false
            }
        }
    }

    async fn heartbeat(&self, a: &Agent) {
        let state = if a.busy.load(Ordering::SeqCst) {
            "busy"
        } else {
            "idle"
        };
        self.post(
            "http:heartbeat",
            "/v1/heartbeat",
            json!({"session_id": a.session, "turn_state": state, "turn_state_at": now_rfc3339(),
                   "wake_channel": "claude-socket"}),
        )
        .await;
    }

    async fn report_limits(&self, a: &Agent) {
        let resets = (time::OffsetDateTime::now_utc() + time::Duration::hours(4))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        self.post(
            "http:limits",
            "/v1/limits",
            json!({"session_id": a.session, "harness": "claude-code", "account_ref": "default",
                   "source": "claude_statusline", "observed_at": now_rfc3339(),
                   "windows": [{"minutes": 300, "used_percent": 10.0, "resets_at": resets},
                               {"minutes": 10080, "used_percent": 20.0}]}),
        )
        .await;
    }

    async fn think(&self, a: &Agent) {
        let ms = self.think.as_millis() as u64;
        let jitter = if ms == 0 {
            0
        } else {
            ms / 2 + next_rand(&a.rng) % ms
        };
        tokio::time::sleep(Duration::from_millis(jitter)).await;
    }

    fn running(&self) -> bool {
        !self.stop.load(Ordering::SeqCst)
    }

    /// Counts a call in flight until the guard drops; `None` once the step has stopped.
    fn start_call(&self) -> Option<InFlight<'_>> {
        self.inflight.fetch_add(1, Ordering::SeqCst);
        let guard = InFlight(&self.inflight);
        self.running().then_some(guard)
    }
}

/// One call in flight (see `Shared::start_call`).
struct InFlight<'a>(&'a AtomicU64);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn connect_agent(sh: &Arc<Shared>, idx: usize, per_project: usize) -> Result<Agent, String> {
    let session = uuid::Uuid::now_v7().to_string();
    let project = idx / per_project.max(1);
    let host = host_name(&sh.ns, idx);
    let project_key = project_key(&sh.ns, project);
    let r = sh
        .http
        .post(format!("{}/v1/register", sh.base))
        .bearer_auth(&sh.token)
        .timeout(CALL_TIMEOUT)
        .json(
            &json!({"session_id": session, "host": host, "harness": "claude-code",
                      "project_key": project_key}),
        )
        .send()
        .await
        .map_err(|e| format!("register: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("register: HTTP {}", r.status()));
    }
    let mut headers = HashMap::new();
    for (k, v) in [
        ("x-axl-host", host.as_str()),
        ("x-axl-harness", "claude-code"),
        ("x-axl-project", &project_key),
        ("x-axl-session", &session),
    ] {
        headers.insert(
            HeaderName::from_static(k),
            HeaderValue::from_str(v).map_err(|e| e.to_string())?,
        );
    }
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("{}/mcp", sh.base))
            .auth_header(sh.token.clone())
            .custom_headers(headers),
    );
    let mcp = tokio::time::timeout(
        CALL_TIMEOUT,
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("axle-soak", env!("CARGO_PKG_VERSION")),
        )
        .serve(transport),
    )
    .await
    .map_err(|_| "mcp connect timed out".to_string())?
    .map_err(|e| format!("mcp connect: {e}"))?;
    let mut agent = Agent {
        idx,
        session,
        mcp,
        label: String::new(),
        rng: Mutex::new(idx as u64 ^ 0x5eed),
        busy: AtomicBool::new(false),
        wakes: Mutex::new(WakeHistory::default()),
    };
    sh.heartbeat(&agent).await;
    let me = sh
        .call(&agent, "whoami", json!({}))
        .await
        .ok_or("whoami failed")?;
    agent.label = me["agent"].as_str().unwrap_or_default().to_string();
    Ok(agent)
}

fn pick_peer(sh: &Shared, a: &Agent) -> Option<String> {
    let labels = sh.labels.lock().unwrap();
    if labels.len() < 2 {
        return None;
    }
    loop {
        let (i, l) = &labels[(next_rand(&a.rng) % labels.len() as u64) as usize];
        if *i != a.idx {
            return Some(l.clone());
        }
    }
}

/// Completes a task the agent holds: renew, then complete.
async fn finish(sh: &Shared, a: &Agent, id: &str) {
    sh.call(a, "task_renew", json!({"id": id})).await;
    if sh
        .call(
            a,
            "task_complete",
            json!({"id": id, "summary": "soak: done", "tests": ["soak"]}),
        )
        .await
        .is_some()
    {
        sh.tasks_done.fetch_add(1, Ordering::Relaxed);
    }
}

async fn agent_loop(sh: Arc<Shared>, a: Arc<Agent>) {
    // Spread the first calls over one think time.
    sh.think(&a).await;
    while sh.running() {
        sh.call(&a, "whoami", json!({})).await;
        sh.think(&a).await;
        let inbox = sh.call(&a, "fetch_inbox", json!({"limit": 20})).await;
        let ids: Vec<Value> = inbox
            .as_ref()
            .and_then(|v| v["messages"].as_array())
            .map(|m| m.iter().map(|m| m["id"].clone()).collect())
            .unwrap_or_default();
        let available = inbox
            .as_ref()
            .and_then(|v| v["available_total"].as_u64())
            .unwrap_or(0);
        if !ids.is_empty() {
            sh.think(&a).await;
            sh.call(&a, "ack_messages", json!({"ids": ids})).await;
        }
        if !sh.running() {
            break;
        }
        sh.think(&a).await;
        if let Some(peer) = pick_peer(&sh, &a) {
            let t0 = Instant::now();
            if let Some(r) = sh
                .call(
                    &a,
                    "send_message",
                    json!({"to": {"agent": peer}, "subject": "soak", "body": "soak test message"}),
                )
                .await
                && let Some(id) = r["id"].as_str()
            {
                sh.lags.lock().unwrap().start(id, t0);
            }
        }
        if !sh.running() {
            break;
        }
        sh.think(&a).await;
        let t0 = Instant::now();
        let created = sh
            .call(
                &a,
                "task_create",
                json!({"title": format!("soak task from {}", a.idx), "body": "soak"}),
            )
            .await;
        if let Some(id) = created.as_ref().and_then(|v| v["id"].as_str()) {
            sh.lags.lock().unwrap().start(id, t0);
            sh.think(&a).await;
            if sh.call(&a, "task_claim", json!({"id": id})).await.is_some() {
                sh.think(&a).await;
                finish(&sh, &a, id).await;
            }
        }
        // Pick up a leftover task now and then (burst tasks no wake reached).
        if available > 0 && next_rand(&a.rng) % 10 < 3 && sh.running() {
            sh.think(&a).await;
            if let Some(t) = sh.call(&a, "task_claim", json!({"next": true})).await
                && let Some(id) = t["id"].as_str().map(str::to_string)
            {
                finish(&sh, &a, &id).await;
            }
        }
        sh.think(&a).await;
    }
}

async fn heartbeat_loop(sh: Arc<Shared>, a: Arc<Agent>) {
    let offset = next_rand(&a.rng) % HEARTBEAT.as_millis() as u64;
    tokio::time::sleep(Duration::from_millis(offset)).await;
    let mut beat = 0u64;
    while sh.running() {
        sh.heartbeat(&a).await;
        // A fresh, low limit reading every 5 minutes (usable for 15), so autonomy's
        // subscription gate lets the agent be woken.
        if beat.is_multiple_of(10) {
            sh.report_limits(&a).await;
        }
        beat += 1;
        tokio::time::sleep(HEARTBEAT).await;
    }
}

/// Asks the server whether an autonomy wake still owns a live reservation
/// (`POST /v1/wake/validate`), as the bridge does before delivering one. Anything but a
/// clear `valid: true` counts as invalid: autonomy wakes fail closed.
async fn validate_wake(sh: &Shared, a: &Agent, wake_id: Option<&str>) -> bool {
    let Some(wake_id) = wake_id else {
        return false;
    };
    let Some(_inflight) = sh.start_call() else {
        return false;
    };
    let t = Instant::now();
    let r = sh
        .http
        .post(format!("{}/v1/wake/validate", sh.base))
        .bearer_auth(&sh.token)
        .json(&json!({"session_id": a.session, "wake_id": wake_id}))
        .timeout(CALL_TIMEOUT)
        .send()
        .await;
    let took = t.elapsed();
    let op = "http:wake_validate";
    match r {
        Ok(r) if r.status().is_success() => {
            let valid = r
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v["valid"].as_bool());
            match valid {
                Some(true) => sh.stats.record(op, took, Outcome::Ok, None),
                // A reservation that lapsed or moved on: the bridge drops the wake.
                Some(false) => sh
                    .stats
                    .record(op, took, Outcome::Refused, Some("valid: false")),
                None => sh
                    .stats
                    .record(op, took, Outcome::Error, Some("response omitted `valid`")),
            }
            valid == Some(true)
        }
        Ok(r) => {
            let detail = format!("{}", r.status());
            sh.stats.record(op, took, Outcome::Error, Some(&detail));
            false
        }
        Err(e) if e.is_timeout() => {
            sh.stats.record(op, took, Outcome::Timeout, Some("timeout"));
            false
        }
        Err(e) => {
            sh.stats
                .record(op, took, Outcome::Error, Some(&e.to_string()));
            false
        }
    }
}

/// A `WakeRequested` or (with `autonomy`) `AutonomyWakeRequested` frame for this agent.
async fn handle_wake(sh: Arc<Shared>, a: Arc<Agent>, data: Value, at: Instant, autonomy: bool) {
    let task = data["task"].as_str().map(str::to_string);
    let trigger = data["trigger"].as_str().unwrap_or("?");
    let key = if autonomy {
        format!("autonomy:{trigger}")
    } else {
        trigger.to_string()
    };
    *sh.wake_triggers.lock().unwrap().entry(key).or_default() += 1;
    if autonomy && !validate_wake(&sh, &a, data["id"].as_str()).await {
        return;
    }
    // An autonomy wake offers a task that waited on purpose (the idle time), so its delay
    // is not delivery lag; only the router's own wakes are timed.
    if let Some(id) = task.as_ref().filter(|_| !autonomy) {
        // The history before this wake, to judge whether the router could send it at once.
        let hist = a.wakes.lock().unwrap().clone();
        sh.lags.lock().unwrap().arrive(
            id,
            at,
            Box::new(move |t0| {
                if hist.immediate(t0) {
                    LagKind::Wake
                } else {
                    LagKind::WakeDeferred
                }
            }),
        );
    }
    {
        let mut h = a.wakes.lock().unwrap();
        h.arrivals.push_back(at);
        while h.arrivals.len() > 64 {
            h.arrivals.pop_front();
        }
    }
    // What a bridge and its harness do: report the wake typed in, go busy, act, go idle.
    a.busy.store(true, Ordering::SeqCst);
    let busy_from = Instant::now();
    sh.post(
        "http:wake_result",
        "/v1/wake/result",
        json!({"session_id": a.session, "task_id": task, "outcome": "sent", "detail": null}),
    )
    .await;
    sh.post(
        "http:turn",
        "/v1/turn",
        json!({"session_id": a.session, "state": "busy", "at": now_rfc3339()}),
    )
    .await;
    if let Some(id) = &task
        && sh.call(&a, "task_claim", json!({"id": id})).await.is_some()
    {
        finish(&sh, &a, id).await;
    }
    sh.post(
        "http:turn",
        "/v1/turn",
        json!({"session_id": a.session, "state": "idle", "at": now_rfc3339()}),
    )
    .await;
    a.busy.store(false, Ordering::SeqCst);
    let mut h = a.wakes.lock().unwrap();
    h.busy_spans.push_back((busy_from, Instant::now()));
    while h.busy_spans.len() > 64 {
        h.busy_spans.pop_front();
    }
}

/// Reads the agent's event stream until the step aborts it. It deliberately ignores the
/// stop flag (which only halts new work): frames for work started in the window, such as a
/// late `WakeRequested` for a `task_create` still in flight, keep being measured through the
/// drain, and `drive` aborts this task only after the drain.
async fn events_loop(sh: Arc<Shared>, a: Arc<Agent>) {
    let mut first = true;
    loop {
        if !first {
            sh.sse_reconnects.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        first = false;
        let r = sh
            .http
            .get(format!("{}/v1/events?session={}", sh.base, a.session))
            .bearer_auth(&sh.token)
            .send()
            .await;
        let Ok(r) = r else { continue };
        if !r.status().is_success() {
            continue;
        }
        let mut parser = SseParser::default();
        let mut stream = r.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else { break };
            let at = Instant::now();
            for (event, data) in parser.push(&chunk) {
                let data: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
                match event.as_str() {
                    "MessageCreated" => {
                        if let Some(id) = data["id"].as_str() {
                            sh.lags
                                .lock()
                                .unwrap()
                                .arrive(id, at, Box::new(|_| LagKind::Event));
                        }
                    }
                    "WakeRequested" | "AutonomyWakeRequested"
                        if data["session"].as_str() == Some(&a.session) =>
                    {
                        let autonomy = event == "AutonomyWakeRequested";
                        tokio::spawn(handle_wake(sh.clone(), a.clone(), data, at, autonomy));
                    }
                    "Lagged" => {
                        // The data is how many events the server dropped for this stream.
                        sh.lagged_frames.fetch_add(1, Ordering::Relaxed);
                        let dropped = match &data {
                            Value::Number(n) => n.as_u64(),
                            Value::String(t) => t.trim().parse().ok(),
                            _ => None,
                        };
                        sh.lagged_events
                            .fetch_add(dropped.unwrap_or(0), Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Every `every`, one random agent creates `size` tasks back to back and leaves them open:
/// the new-task fan-out wakes its project's idle agents, and the first claim wins.
async fn burst_loop(sh: Arc<Shared>, agents: Arc<Vec<Arc<Agent>>>, every: Duration, size: usize) {
    let rng = Mutex::new(0xb0b5_u64);
    loop {
        tokio::time::sleep(every).await;
        if !sh.running() || agents.is_empty() {
            return;
        }
        let a = &agents[(next_rand(&rng) % agents.len() as u64) as usize];
        for i in 0..size {
            let t0 = Instant::now();
            if let Some(r) = sh
                .call(
                    a,
                    "task_create",
                    json!({"title": format!("soak burst {i} from {}", a.idx), "body": "burst"}),
                )
                .await
                && let Some(id) = r["id"].as_str()
            {
                sh.lags.lock().unwrap().start(id, t0);
            }
        }
    }
}

// ------------------------------------------------------------------ one step

struct StepResult {
    json: Value,
    pass: bool,
}

async fn run_step(
    args: &Args,
    remote: Option<&Target>,
    n: usize,
    secs: u64,
    label: &str,
    step: usize,
) -> Result<StepResult, String> {
    if let Some(base) = remote {
        eprintln!("[{label}] driving the remote server with {n} agents");
        let target = Target {
            ns: format!("{}-s{step}", base.ns),
            ..base.clone()
        };
        let mut result = drive(args, &target, n, secs, label).await?;
        // The server's log is the pod's: read it with `kubectl logs`.
        result.json["server_log"] = Value::Null;
        result.json["namespace"] = json!(target.ns);
        return write_step(args, label, result);
    }
    eprintln!(
        "[{label}] starting a {} server for {n} agents",
        args.backend
    );
    let mut server = Server::start(args, label).await?;
    let result = drive(args, &Target::local(&server), n, secs, label).await;
    server.stop().await;
    let mut result = result?;
    // Busy and locked errors, and internal errors, from the server's log.
    let log = std::fs::read_to_string(&server.log).unwrap_or_default();
    let count = |needle: &str| log.lines().filter(|l| l.contains(needle)).count();
    let busy = count("database is locked") + count("SQLITE_BUSY") + count("database is busy");
    let internal = count("internal error");
    let pool_timeouts = count("pool timed out");
    result.json["server_log"] = json!({
        "sqlite_busy_or_locked": busy,
        "internal_errors": internal,
        "pool_timeouts": pool_timeouts,
        "lines": log.lines().count(),
    });
    if busy + internal + pool_timeouts > 0 {
        result.pass = false;
        result.json["pass"] = json!(false);
        if let Some(r) = result.json["fail_reasons"].as_array_mut() {
            r.push(json!(format!(
                "server log: {busy} busy/locked, {internal} internal errors, {pool_timeouts} pool timeouts"
            )));
        }
    }
    write_step(args, label, result)
}

/// Writes a step's `<label>.json` and `<label>.md` and prints its one-line verdict.
fn write_step(args: &Args, label: &str, result: StepResult) -> Result<StepResult, String> {
    let path = args.out.join(format!("{label}.json"));
    std::fs::write(&path, serde_json::to_string_pretty(&result.json).unwrap())
        .map_err(|e| e.to_string())?;
    std::fs::write(
        args.out.join(format!("{label}.md")),
        step_markdown(&result.json),
    )
    .map_err(|e| e.to_string())?;
    eprintln!(
        "[{label}] {} — {}",
        if result.pass { "PASS" } else { "FAIL" },
        one_line(&result.json)
    );
    Ok(result)
}

async fn drive(
    args: &Args,
    server: &Target,
    n: usize,
    secs: u64,
    label: &str,
) -> Result<StepResult, String> {
    server.ensure_settings().await?;
    let sh = Arc::new(Shared {
        base: server.base.clone(),
        ns: server.ns.clone(),
        token: server.token.clone(),
        http: reqwest::Client::builder()
            .pool_max_idle_per_host(256)
            .build()
            .map_err(|e| e.to_string())?,
        stats: Stats::default(),
        lags: Mutex::new(Lags::default()),
        labels: Mutex::new(Vec::new()),
        think: Duration::from_millis(args.think_ms),
        stop: AtomicBool::new(false),
        sse_reconnects: AtomicU64::new(0),
        lagged_frames: AtomicU64::new(0),
        lagged_events: AtomicU64::new(0),
        tasks_done: AtomicU64::new(0),
        inflight: AtomicU64::new(0),
        wake_triggers: Mutex::new(HashMap::new()),
    });
    // Connect every agent first (at most 32 at a time); the setup is not measured.
    let setup = Instant::now();
    let sem = Arc::new(tokio::sync::Semaphore::new(32));
    let mut joins = Vec::new();
    for idx in 0..n {
        let sh = sh.clone();
        let sem = sem.clone();
        let per = args.agents_per_project;
        joins.push(tokio::spawn(async move {
            let _p = sem.acquire().await;
            connect_agent(&sh, idx, per).await
        }));
    }
    let mut agents = Vec::new();
    for j in joins {
        match j.await {
            Ok(Ok(a)) => agents.push(Arc::new(a)),
            Ok(Err(e)) => return Err(format!("agent setup: {e}")),
            Err(e) => return Err(format!("agent setup panicked: {e}")),
        }
    }
    *sh.labels.lock().unwrap() = agents.iter().map(|a| (a.idx, a.label.clone())).collect();
    let setup_s = setup.elapsed().as_secs_f64();
    eprintln!("[{label}] {n} agents connected in {setup_s:.1}s; measuring {secs}s");
    // The setup's own calls are not part of the measurement.
    sh.stats.reset();
    let agents = Arc::new(agents);
    let mut tasks = Vec::new();
    for a in agents.iter() {
        tasks.push(tokio::spawn(events_loop(sh.clone(), a.clone())));
    }
    // Let the streams open before the first event they should see.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for a in agents.iter() {
        tasks.push(tokio::spawn(heartbeat_loop(sh.clone(), a.clone())));
        tasks.push(tokio::spawn(agent_loop(sh.clone(), a.clone())));
    }
    tasks.push(tokio::spawn(burst_loop(
        sh.clone(),
        agents.clone(),
        Duration::from_secs(args.burst_every_secs.max(1)),
        args.burst_size,
    )));
    let pg = match &server.pg_stat {
        Some((url, db)) => Some((pg_admin(url).await?, db.clone())),
        None => None,
    };
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(secs);
    let mut samples = Vec::new();
    // The store histograms and gauges: at the start, every minute, and at the deadline.
    let mut scrapes = Vec::new();
    let mut scrape_failures = 0u64;
    let take_scrape = async |scrapes: &mut Vec<Scrape>, failures: &mut u64| {
        let Some(url) = &server.metrics else { return };
        match scrape(&sh.http, url, t0).await {
            Ok(s) => scrapes.push(s),
            Err(e) => {
                *failures += 1;
                eprintln!("[{label}] metrics scrape failed: {e}");
            }
        }
    };
    take_scrape(&mut scrapes, &mut scrape_failures).await;
    let scrape_every = Duration::from_secs(args.scrape_secs.max(1));
    let mut next_scrape = t0 + scrape_every;
    while Instant::now() < deadline {
        samples.push(sample(server, &sh.http, t0, pg.as_ref()).await);
        if Instant::now() >= next_scrape {
            take_scrape(&mut scrapes, &mut scrape_failures).await;
            next_scrape += scrape_every;
        }
        let left = deadline
            .min(next_scrape)
            .saturating_duration_since(Instant::now());
        tokio::time::sleep(left.min(SAMPLE_EVERY)).await;
    }
    // The deadline: stop generating work first, so the latency window ends with the
    // resource samples; no new call starts from here on.
    sh.stop.store(true, Ordering::SeqCst);
    let measured = t0.elapsed().as_secs_f64();
    take_scrape(&mut scrapes, &mut scrape_failures).await;
    samples.push(sample(server, &sh.http, t0, pg.as_ref()).await);
    // Let the calls in flight finish or time out (each is bounded by CALL_TIMEOUT), so the
    // slowest ones and their timeouts are counted; the event streams stay open meanwhile,
    // so their frames are counted too.
    let drain_from = Instant::now();
    let drain_limit = CALL_TIMEOUT + Duration::from_secs(5);
    while sh.inflight.load(Ordering::SeqCst) > 0 && drain_from.elapsed() < drain_limit {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let undrained = sh.inflight.load(Ordering::SeqCst);
    let drain_s = drain_from.elapsed().as_secs_f64();
    // Diagnostics only, after the drain and bounded (the request and its body).
    let fetch = async {
        let r = sh
            .http
            .get(format!("{}/v1/autonomy", sh.base))
            .bearer_auth(&sh.token)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        r.json::<Value>().await.map_err(|e| e.to_string())
    };
    let autonomy = match tokio::time::timeout(DIAG_TIMEOUT, fetch).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => json!({"error": e}),
        Err(_) => json!({"error": format!("timed out after {} s", DIAG_TIMEOUT.as_secs())}),
    };
    // Only now end the streams and the loops still sleeping.
    for t in tasks {
        t.abort();
        let _ = t.await;
    }
    if let Some((pool, _)) = pg {
        pool.close().await;
    }
    // The MCP sessions are not closed one by one: the server is killed next.
    let mut result = summarize(args, &sh, n, measured, setup_s, samples, autonomy);
    result.json["drain_s"] = json!(round(drain_s));
    result.json["undrained_calls"] = json!(undrained);
    result.json["metrics_scrapes"] = json!(scrapes.len());
    result.json["metrics_scrape_failures"] = json!(scrape_failures);
    if let (Some(first), Some(last)) = (scrapes.first(), scrapes.last()) {
        result.json["store_profile"] = store_profile(first, last, TOP_METHODS);
        result.json["db_gauges"] = db_gauges(first, last);
    }
    result.json["store_intervals"] = scrapes
        .windows(2)
        .enumerate()
        .map(|(i, w)| {
            json!({
                "interval": i,
                "from_s": round(w[0].t_s),
                "to_s": round(w[1].t_s),
                "profile": store_profile(&w[0], &w[1], TOP_METHODS_PER_MINUTE),
                "methods": method_totals(&w[0], &w[1]),
                "gauges": db_gauges(&w[0], &w[1]),
            })
        })
        .collect::<Vec<_>>()
        .into();
    result.json["store_drift"] = store_drift(&result.json["store_intervals"]);
    Ok(result)
}

// ------------------------------------------------------------------ store profile

/// Store methods listed per step, and per minute.
const TOP_METHODS: usize = 15;
const TOP_METHODS_PER_MINUTE: usize = 5;

/// One histogram as scraped: cumulative counts by upper bound (`f64::INFINITY` for `+Inf`),
/// the sum of the observations in seconds, and their count.
#[derive(Clone, Default, Debug)]
struct Hist {
    buckets: Vec<(f64, f64)>,
    sum: f64,
    count: f64,
}

impl Hist {
    /// `self - before` (a counter reset, which a step's one server never has, clamps at 0).
    fn minus(&self, before: Option<&Hist>) -> Hist {
        let Some(b) = before else {
            return self.clone();
        };
        let at = |le: f64| {
            b.buckets
                .iter()
                .find(|(l, _)| *l == le)
                .map_or(0.0, |(_, c)| *c)
        };
        Hist {
            buckets: self
                .buckets
                .iter()
                .map(|(le, c)| (*le, (c - at(*le)).max(0.0)))
                .collect(),
            sum: (self.sum - b.sum).max(0.0),
            count: (self.count - b.count).max(0.0),
        }
    }

    /// The `q` quantile in milliseconds, interpolated linearly inside the bucket that crosses
    /// it (`histogram_quantile`'s rule). Past the last finite bound, that bound.
    fn quantile_ms(&self, q: f64) -> Option<f64> {
        if self.count <= 0.0 {
            return None;
        }
        let target = q * self.count;
        let (mut lo, mut below) = (0.0, 0.0);
        for (le, c) in &self.buckets {
            if *c >= target {
                if le.is_infinite() {
                    return Some(lo * 1000.0);
                }
                let width = c - below;
                let frac = if width > 0.0 {
                    (target - below) / width
                } else {
                    1.0
                };
                return Some((lo + (le - lo) * frac) * 1000.0);
            }
            (lo, below) = (*le, *c);
        }
        Some(lo * 1000.0)
    }
}

/// What the profile reads from one `/metrics` scrape.
#[derive(Clone, Default, Debug)]
struct Scrape {
    /// Seconds since the step's measurement started.
    t_s: f64,
    /// `axl_store_query_seconds` by `method`.
    methods: HashMap<String, Hist>,
    /// `axl_db_pool_acquire_seconds`.
    acquire: Option<Hist>,
    pool_in_use: Option<f64>,
    pool_idle: Option<f64>,
    /// `axl_table_rows` by `table`.
    table_rows: BTreeMap<String, f64>,
    wal_bytes: Option<f64>,
    /// `axl_process_resident_memory_bytes` and `axl_process_open_fds`.
    rss_bytes: Option<f64>,
    open_fds: Option<f64>,
    /// `axl_build_info`'s `version`.
    version: Option<String>,
}

/// `name{a="1",b="2"} value` → (`name`, labels, value). `None` for comments and blanks.
/// A sample's labels, as (name, value) pairs.
type Labels<'a> = Vec<(&'a str, &'a str)>;

fn parse_sample(line: &str) -> Option<(&str, Labels<'_>, f64)> {
    if line.starts_with('#') || line.is_empty() {
        return None;
    }
    let (series, value) = line.rsplit_once(' ')?;
    let value = match value {
        "+Inf" => f64::INFINITY,
        v => v.parse().ok()?,
    };
    let (name, labels) = match series.split_once('{') {
        Some((name, rest)) => {
            let inner = rest.strip_suffix('}')?;
            let labels = inner
                .split("\",")
                .filter_map(|kv| {
                    let (k, v) = kv.split_once('=')?;
                    Some((k, v.trim_matches('"')))
                })
                .collect();
            (name, labels)
        }
        None => (series, Vec::new()),
    };
    Some((name, labels, value))
}

fn parse_scrape(body: &str, t_s: f64) -> Scrape {
    let mut s = Scrape {
        t_s,
        ..Default::default()
    };
    let label = |labels: &[(&str, &str)], key: &str| {
        labels
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_string())
    };
    let le = |labels: &[(&str, &str)]| match label(labels, "le").as_deref() {
        Some("+Inf") => Some(f64::INFINITY),
        Some(v) => v.parse().ok(),
        None => None,
    };
    for line in body.lines() {
        let Some((name, labels, v)) = parse_sample(line) else {
            continue;
        };
        if let Some(part) = name.strip_prefix("axl_store_query_seconds_") {
            let Some(method) = label(&labels, "method") else {
                continue;
            };
            let h = s.methods.entry(method).or_default();
            match part {
                "sum" => h.sum = v,
                "count" => h.count = v,
                "bucket" => {
                    if let Some(le) = le(&labels) {
                        h.buckets.push((le, v));
                    }
                }
                _ => {}
            }
        } else if let Some(part) = name.strip_prefix("axl_db_pool_acquire_seconds_") {
            let h = s.acquire.get_or_insert_with(Hist::default);
            match part {
                "sum" => h.sum = v,
                "count" => h.count = v,
                "bucket" => {
                    if let Some(le) = le(&labels) {
                        h.buckets.push((le, v));
                    }
                }
                _ => {}
            }
        } else if name == "axl_db_pool_connections" {
            match label(&labels, "state").as_deref() {
                Some("in_use") => s.pool_in_use = Some(v),
                Some("idle") => s.pool_idle = Some(v),
                _ => {}
            }
        } else if name == "axl_table_rows" {
            if let Some(t) = label(&labels, "table") {
                s.table_rows.insert(t, v);
            }
        } else if name == "axl_sqlite_wal_bytes" {
            s.wal_bytes = Some(v);
        } else if name == "axl_process_resident_memory_bytes" {
            s.rss_bytes = Some(v);
        } else if name == "axl_process_open_fds" {
            s.open_fds = Some(v);
        } else if name == "axl_build_info" {
            s.version = label(&labels, "version");
        }
    }
    for h in s.methods.values_mut().chain(s.acquire.as_mut()) {
        h.buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    s
}

async fn scrape(http: &reqwest::Client, url: &str, t0: Instant) -> Result<Scrape, String> {
    let fetch = async {
        let r = http.get(url).send().await.map_err(|e| e.to_string())?;
        if !r.status().is_success() {
            return Err(format!("HTTP {}", r.status()));
        }
        r.text().await.map_err(|e| e.to_string())
    };
    let body = tokio::time::timeout(DIAG_TIMEOUT, fetch)
        .await
        .map_err(|_| "timed out".to_string())??;
    Ok(parse_scrape(&body, t0.elapsed().as_secs_f64()))
}

/// Store time between two scrapes: the total, and the `top` methods by total time with their
/// calls, share, mean and approximate p95.
fn store_profile(a: &Scrape, b: &Scrape, top: usize) -> Value {
    let mut rows: Vec<(String, Hist)> = b
        .methods
        .iter()
        .map(|(m, h)| (m.clone(), h.minus(a.methods.get(m))))
        .filter(|(_, h)| h.count > 0.0)
        .collect();
    let total_s: f64 = rows.iter().map(|(_, h)| h.sum).sum();
    let calls: f64 = rows.iter().map(|(_, h)| h.count).sum();
    rows.sort_by(|x, y| y.1.sum.total_cmp(&x.1.sum));
    let methods: Vec<Value> = rows
        .iter()
        .take(top)
        .map(|(m, h)| {
            json!({
                "method": m,
                "calls": h.count as u64,
                "total_s": round3(h.sum),
                "share_pct": round(if total_s > 0.0 { h.sum / total_s * 100.0 } else { 0.0 }),
                "mean_ms": round3(h.sum / h.count * 1000.0),
                "p95_ms": h.quantile_ms(0.95).map(round3),
            })
        })
        .collect();
    json!({
        "seconds": round(b.t_s - a.t_s),
        "store_total_s": round3(total_s),
        "store_calls": calls as u64,
        "methods_seen": rows.len(),
        "top": methods,
    })
}

/// Every method's calls and total seconds between two scrapes: `{method: [calls, total_s]}`.
fn method_totals(a: &Scrape, b: &Scrape) -> Value {
    let mut out = serde_json::Map::new();
    let mut names: Vec<&String> = b.methods.keys().collect();
    names.sort();
    for m in names {
        let d = b.methods[m].minus(a.methods.get(m));
        if d.count > 0.0 {
            out.insert(m.clone(), json!([d.count as u64, round3(d.sum)]));
        }
    }
    out.into()
}

/// One scrape interval of a step: its bounds (seconds since the measurement started) and
/// every method's calls and store seconds in it.
struct Interval {
    from_s: f64,
    to_s: f64,
    methods: HashMap<String, (f64, f64)>,
}

impl Interval {
    fn from_json(v: &Value) -> Option<Interval> {
        let methods = v["methods"]
            .as_object()?
            .iter()
            .map(|(name, m)| {
                (
                    name.clone(),
                    (m[0].as_f64().unwrap_or(0.0), m[1].as_f64().unwrap_or(0.0)),
                )
            })
            .collect();
        Some(Interval {
            from_s: v["from_s"].as_f64()?,
            to_s: v["to_s"].as_f64()?,
            methods,
        })
    }
}

/// Per method, calls per minute and store seconds per minute over the intervals whose
/// midpoint lies in `[lo, hi)`, divided by the time those intervals cover (not by how many
/// there are, so a missed scrape or a `--scrape-secs` other than 60 does not skew them).
/// `None` when no interval falls in the window.
fn window_rates(intervals: &[Interval], lo: f64, hi: f64) -> Option<HashMap<String, (f64, f64)>> {
    let inside: Vec<&Interval> = intervals
        .iter()
        .filter(|i| {
            let mid = (i.from_s + i.to_s) / 2.0;
            lo <= mid && mid < hi
        })
        .collect();
    let minutes: f64 = inside.iter().map(|i| (i.to_s - i.from_s) / 60.0).sum();
    if minutes <= 0.0 {
        return None;
    }
    let mut acc: HashMap<String, (f64, f64)> = HashMap::new();
    for i in inside {
        for (name, (calls, secs)) in &i.methods {
            let e = acc.entry(name.clone()).or_default();
            e.0 += calls;
            e.1 += secs;
        }
    }
    for v in acc.values_mut() {
        *v = (v.0 / minutes, v.1 / minutes);
    }
    Some(acc)
}

/// Which methods' store time grew over a long step: per method, calls and store seconds per
/// minute and mean ms in the first third of the measured time against the last third, the
/// 10 with the largest growth in seconds per minute first. `null` for a step shorter than
/// 6 minutes.
fn store_drift(intervals: &Value) -> Value {
    let intervals: Vec<Interval> = intervals
        .as_array()
        .map(|a| a.iter().filter_map(Interval::from_json).collect())
        .unwrap_or_default();
    let (Some(first), Some(last)) = (intervals.first(), intervals.last()) else {
        return Value::Null;
    };
    let (t0, t1) = (first.from_s, last.to_s);
    if t1 - t0 < 360.0 {
        return Value::Null;
    }
    let third = (t1 - t0) / 3.0;
    let (Some(early), Some(late)) = (
        window_rates(&intervals, t0, t0 + third),
        // The end bound is inclusive in spirit: nudge it past the last midpoint.
        window_rates(&intervals, t1 - third, t1 + 1.0),
    ) else {
        return Value::Null;
    };
    let mean = |s: f64, c: f64| (c > 0.0).then(|| round3(s / c * 1000.0));
    let mut rows: Vec<(f64, Value)> = late
        .iter()
        .map(|(name, (calls, secs))| {
            let (c0, s0) = early.get(name).copied().unwrap_or_default();
            let row = json!({
                "method": name,
                "early_calls_per_min": round(c0),
                "late_calls_per_min": round(*calls),
                "early_s_per_min": round3(s0),
                "late_s_per_min": round3(*secs),
                "early_mean_ms": mean(s0, c0),
                "late_mean_ms": mean(*secs, *calls),
            });
            (secs - s0, row)
        })
        .collect();
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    json!({
        "early_window_s": [round(t0), round(t0 + third)],
        "late_window_s": [round(t1 - third), round(t1)],
        "top": rows.into_iter().take(10).map(|r| r.1).collect::<Vec<_>>(),
    })
}

/// The pool, row-count and WAL gauges at `b`, and the pool-acquire waits between `a` and `b`.
fn db_gauges(a: &Scrape, b: &Scrape) -> Value {
    let acquire = b.acquire.as_ref().map(|h| {
        let d = h.minus(a.acquire.as_ref());
        json!({
            "count": d.count as u64,
            "total_s": round3(d.sum),
            "mean_ms": (d.count > 0.0).then(|| round3(d.sum / d.count * 1000.0)),
            "p95_ms": d.quantile_ms(0.95).map(round3),
            "p99_ms": d.quantile_ms(0.99).map(round3),
        })
    });
    // Gauges are whole numbers; scraped as floats, they are reported as integers.
    let whole = |x: Option<f64>| x.map(|v| v.round() as u64);
    let rows: BTreeMap<&str, u64> = b
        .table_rows
        .iter()
        .map(|(t, n)| (t.as_str(), n.round() as u64))
        .collect();
    json!({
        "pool_in_use": whole(b.pool_in_use),
        "pool_idle": whole(b.pool_idle),
        "pool_acquire": acquire,
        "table_rows": rows,
        "wal_bytes": whole(b.wal_bytes),
    })
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn summarize(
    args: &Args,
    sh: &Shared,
    n: usize,
    measured: f64,
    setup_s: f64,
    samples: Vec<Sample>,
    autonomy: Value,
) -> StepResult {
    let ops = std::mem::take(&mut *sh.stats.ops.lock().unwrap());
    // Calls per minute, p50, p95 and failures: whether the server degrades over the window.
    let timeline: Vec<Value> = std::mem::take(&mut sh.stats.minutes.lock().unwrap().1)
        .into_iter()
        .enumerate()
        .map(|(i, (lat, failed))| {
            let mut d = dist(lat);
            d["minute"] = json!(i);
            d["failed"] = json!(failed);
            d
        })
        .collect();
    let mut all = Vec::new();
    let mut per_op = serde_json::Map::new();
    let (mut errors, mut timeouts, mut refused, mut total) = (0, 0, 0, 0);
    let mut names: Vec<_> = ops.keys().copied().collect();
    names.sort();
    for name in names {
        let s = &ops[name];
        all.extend_from_slice(&s.lat_us);
        errors += s.errors;
        timeouts += s.timeouts;
        refused += s.refused;
        total += s.lat_us.len() as u64;
        let mut d = dist(s.lat_us.clone());
        d["ok"] = json!(s.ok);
        d["refused"] = json!(s.refused);
        d["errors"] = json!(s.errors);
        d["timeouts"] = json!(s.timeouts);
        d["samples"] = json!(s.samples);
        per_op.insert(name.to_string(), d);
    }
    let overall = dist(all);
    let lags = std::mem::take(&mut *sh.lags.lock().unwrap());
    let wake = dist(lags.wake);
    let wake_deferred = dist(lags.wake_deferred);
    let event = dist(lags.event);
    let rss = rss_trend(&samples);
    let max = |f: fn(&Sample) -> u64| samples.iter().map(f).max().unwrap_or(0);
    let pg_max = samples.iter().filter_map(|s| s.pg_conns).max();
    let cpu: Vec<f64> = samples.iter().filter_map(|s| s.cpu_pct).collect();
    let cpu_mean = (!cpu.is_empty()).then(|| round(cpu.iter().sum::<f64>() / cpu.len() as f64));

    let mut fail = Vec::new();
    let p95 = overall["p95_ms"].as_f64().unwrap_or(0.0);
    if p95 >= args.target_p95_ms {
        fail.push(format!("p95 {p95} ms ≥ {} ms", args.target_p95_ms));
    }
    if errors + timeouts > 0 {
        fail.push(format!("{errors} errors, {timeouts} timeouts"));
    }
    let wake_p95 = wake["p95_ms"].as_f64().unwrap_or(0.0);
    if wake_p95 >= args.target_wake_p95_ms {
        fail.push(format!(
            "wake lag p95 {wake_p95} ms ≥ {} ms",
            args.target_wake_p95_ms
        ));
    }
    if wake["count"].as_u64() == Some(0) {
        fail.push("no new-task wake was measured".into());
    }
    let slope = rss["slope_pct"].as_f64().unwrap_or(0.0);
    // A fresh server's caches (SQLite pages, connection pools, per-session state) still
    // fill for the first minutes, so growth is only judged over a long enough window.
    // Without readings (a remote target without `--metrics-url`, or failed scrapes) the
    // trend has no start, and growth cannot be judged: that fails a judged window.
    let rss_measured = !rss["start_mb"].is_null() && rss_covers(&samples, measured);
    let rss_judged = measured >= args.rss_judge_secs as f64 && rss_measured;
    if measured >= args.rss_judge_secs as f64 && !rss_measured {
        fail.push("no RSS readings to judge memory growth (see --metrics-url)".into());
    }
    let lagged_frames = sh.lagged_frames.load(Ordering::Relaxed);
    let lagged_events = sh.lagged_events.load(Ordering::Relaxed);
    if lagged_frames > 0 {
        // Lost frames are missing from the lag numbers, so they cannot be trusted.
        fail.push(format!(
            "event stream overflowed: {lagged_events} frames lost ({lagged_frames} Lagged)"
        ));
    }
    if rss_judged && slope >= args.target_rss_slope_pct {
        fail.push(format!(
            "RSS grew {slope}% ≥ {}%",
            args.target_rss_slope_pct
        ));
    }
    let pass = fail.is_empty();
    let json = json!({
        "backend": args.mode(),
        "agents": n,
        "projects": n.div_ceil(args.agents_per_project.max(1)),
        "think_ms": args.think_ms,
        "setup_s": round(setup_s),
        "measured_s": round(measured),
        "calls": total,
        "calls_per_s": round(total as f64 / measured.max(1.0)),
        "refused": refused,
        "errors": errors,
        "timeouts": timeouts,
        "latency": overall,
        "ops": per_op,
        "wake_lag": wake,
        "wake_lag_deferred": wake_deferred,
        "event_lag": event,
        "sse_reconnects": sh.sse_reconnects.load(Ordering::Relaxed),
        "lagged_frames": lagged_frames,
        "lagged_events": lagged_events,
        "tasks_completed": sh.tasks_done.load(Ordering::Relaxed),
        "wakes_by_trigger": *sh.wake_triggers.lock().unwrap(),
        "rss": rss,
        "rss_judged": rss_judged,
        "max_fds": max(|s| s.fds),
        "cpu_pct_mean": cpu_mean,
        "max_sockets": samples.iter().filter_map(|s| s.sockets).max(),
        "max_pg_connections": pg_max,
        "samples": samples,
        "timeline": timeline,
        "autonomy": autonomy,
        "pass": pass,
        "fail_reasons": fail,
    });
    StepResult { json, pass }
}

/// Whether the RSS readings cover the window: at least half the samples have one, the first
/// within its first quarter and the last within its final tenth. Readings from a short
/// stretch say nothing about growth over the rest.
fn rss_covers(samples: &[Sample], measured: f64) -> bool {
    let valid: Vec<f64> = samples
        .iter()
        .filter(|s| s.rss_kb > 0)
        .map(|s| s.t_s)
        .collect();
    match (valid.first(), valid.last()) {
        (Some(first), Some(last)) => {
            valid.len() * 2 >= samples.len() && *first <= measured * 0.25 && *last >= measured * 0.9
        }
        _ => false,
    }
}

/// RSS start, end, max and the growth over the window, from a least-squares line over the
/// samples after the first quarter (the warm-up), as a percentage of its starting value.
fn rss_trend(samples: &[Sample]) -> Value {
    let pts: Vec<(f64, f64)> = samples
        .iter()
        .filter(|s| s.rss_kb > 0)
        .map(|s| (s.t_s, s.rss_kb as f64))
        .collect();
    // The warm-up: the first quarter of the window, and at least the first 30 s.
    let warm = pts
        .iter()
        .take_while(|p| p.0 < 30.0)
        .count()
        .max(pts.len() / 4)
        .min(pts.len());
    let tail = &pts[warm..];
    let max_mb = pts.iter().map(|p| p.1).fold(0.0, f64::max) / 1024.0;
    if tail.len() < 3 {
        return json!({"start_mb": null, "end_mb": null, "max_mb": round(max_mb), "slope_pct": 0.0});
    }
    let n = tail.len() as f64;
    let mx = tail.iter().map(|p| p.0).sum::<f64>() / n;
    let my = tail.iter().map(|p| p.1).sum::<f64>() / n;
    let sxy: f64 = tail.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let sxx: f64 = tail.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    let (x0, x1) = (tail[0].0, tail[tail.len() - 1].0);
    let start = my + slope * (x0 - mx);
    let end = my + slope * (x1 - mx);
    json!({
        "start_mb": round(pts[0].1 / 1024.0),
        "end_mb": round(pts[pts.len() - 1].1 / 1024.0),
        "max_mb": round(max_mb),
        "slope_pct": round(if start > 0.0 { (end - start) / start * 100.0 } else { 0.0 }),
    })
}

fn f(v: &Value) -> String {
    match v {
        Value::Null => "–".into(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn one_line(j: &Value) -> String {
    format!(
        "{} calls ({}/s), p50 {} p95 {} p99 {} ms, {} errors, {} timeouts, wake p95 {} ms (n={}), event p95 {} ms, RSS {}→{} MB ({}%), fds {}, pg {}, lost frames {}",
        f(&j["calls"]),
        f(&j["calls_per_s"]),
        f(&j["latency"]["p50_ms"]),
        f(&j["latency"]["p95_ms"]),
        f(&j["latency"]["p99_ms"]),
        f(&j["errors"]),
        f(&j["timeouts"]),
        f(&j["wake_lag"]["p95_ms"]),
        f(&j["wake_lag"]["count"]),
        f(&j["event_lag"]["p95_ms"]),
        f(&j["rss"]["start_mb"]),
        f(&j["rss"]["end_mb"]),
        f(&j["rss"]["slope_pct"]),
        f(&j["max_fds"]),
        f(&j["max_pg_connections"]),
        f(&j["lagged_events"]),
    )
}

fn step_markdown(j: &Value) -> String {
    let mut s = format!(
        "# {} agents on {} ({} s)\n\n{}\n\nResult: **{}** {}\n\n",
        f(&j["agents"]),
        j["backend"].as_str().unwrap_or(""),
        f(&j["measured_s"]),
        one_line(j),
        if j["pass"] == json!(true) {
            "pass"
        } else {
            "fail"
        },
        j["fail_reasons"]
            .as_array()
            .map(|r| r
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; "))
            .unwrap_or_default()
    );
    s.push_str(
        "| Operation | Calls | p50 ms | p95 ms | p99 ms | Max ms | Refused | Errors | Timeouts |\n",
    );
    s.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    if let Some(ops) = j["ops"].as_object() {
        for (name, o) in ops {
            s.push_str(&format!(
                "| `{name}` | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                f(&o["count"]),
                f(&o["p50_ms"]),
                f(&o["p95_ms"]),
                f(&o["p99_ms"]),
                f(&o["max_ms"]),
                f(&o["refused"]),
                f(&o["errors"]),
                f(&o["timeouts"]),
            ));
        }
    }
    for (name, key) in [
        ("New-task wake lag (sent at once)", "wake_lag"),
        (
            "New-task wake lag (held by caps or a busy turn)",
            "wake_lag_deferred",
        ),
        ("Message event lag", "event_lag"),
    ] {
        let d = &j[key];
        s.push_str(&format!(
            "| {name} | {} | {} | {} | {} | {} | | | |\n",
            f(&d["count"]),
            f(&d["p50_ms"]),
            f(&d["p95_ms"]),
            f(&d["p99_ms"]),
            f(&d["max_ms"]),
        ));
    }
    if let Some(t) = j["timeline"].as_array().filter(|t| t.len() > 1) {
        s.push_str("\n| Minute | Calls | p50 ms | p95 ms | Errors + timeouts |\n");
        s.push_str("|---:|---:|---:|---:|---:|\n");
        for m in t {
            s.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                f(&m["minute"]),
                f(&m["count"]),
                f(&m["p50_ms"]),
                f(&m["p95_ms"]),
                f(&m["failed"]),
            ));
        }
    }
    s.push_str(&profile_markdown(j));
    s
}

/// The store-time and database-gauge sections of a step's Markdown.
fn profile_markdown(j: &Value) -> String {
    let mut s = String::new();
    let p = &j["store_profile"];
    if let Some(top) = p["top"].as_array() {
        s.push_str(&format!(
            "\n## Store time by method\n\n{} s of store time in {} calls over {} s ({} methods); \
             p95 is interpolated inside the histogram bucket.\n\n",
            f(&p["store_total_s"]),
            f(&p["store_calls"]),
            f(&p["seconds"]),
            f(&p["methods_seen"]),
        ));
        s.push_str("| Method | Calls | Total s | Share | Mean ms | ~p95 ms |\n");
        s.push_str("|---|---:|---:|---:|---:|---:|\n");
        for m in top {
            s.push_str(&format!(
                "| `{}` | {} | {} | {}% | {} | {} |\n",
                m["method"].as_str().unwrap_or(""),
                f(&m["calls"]),
                f(&m["total_s"]),
                f(&m["share_pct"]),
                f(&m["mean_ms"]),
                f(&m["p95_ms"]),
            ));
        }
    }
    let g = &j["db_gauges"];
    if g.is_object() {
        s.push_str(&format!(
            "\nAt the end: pool {} in use, {} idle; pool waits over the step: {} checkouts, \
             {} s in all, mean {} ms, ~p95 {} ms, ~p99 {} ms; WAL {} bytes; rows {}.\n",
            f(&g["pool_in_use"]),
            f(&g["pool_idle"]),
            f(&g["pool_acquire"]["count"]),
            f(&g["pool_acquire"]["total_s"]),
            f(&g["pool_acquire"]["mean_ms"]),
            f(&g["pool_acquire"]["p95_ms"]),
            f(&g["pool_acquire"]["p99_ms"]),
            f(&g["wal_bytes"]),
            rows_text(&g["table_rows"]),
        ));
    }
    if let Some(top) = j["store_drift"]["top"].as_array() {
        s.push_str(&format!(
            "\n## Store time growth\n\nSeconds {}–{} against seconds {}–{}, the methods whose \
             store time per minute grew most (rates over the time the scrapes cover).\n\n",
            f(&j["store_drift"]["early_window_s"][0]),
            f(&j["store_drift"]["early_window_s"][1]),
            f(&j["store_drift"]["late_window_s"][0]),
            f(&j["store_drift"]["late_window_s"][1]),
        ));
        s.push_str("| Method | Calls/min early → late | Store s/min early → late | Mean ms early → late |\n");
        s.push_str("|---|---:|---:|---:|\n");
        for m in top {
            s.push_str(&format!(
                "| `{}` | {} → {} | {} → {} | {} → {} |\n",
                m["method"].as_str().unwrap_or(""),
                f(&m["early_calls_per_min"]),
                f(&m["late_calls_per_min"]),
                f(&m["early_s_per_min"]),
                f(&m["late_s_per_min"]),
                f(&m["early_mean_ms"]),
                f(&m["late_mean_ms"]),
            ));
        }
    }
    if let Some(mins) = j["store_intervals"].as_array().filter(|m| m.len() > 2) {
        s.push_str("\n## Store time per scrape interval\n\nRates are per minute of the interval, so a missed scrape (a longer interval) reads the same.\n\n");
        s.push_str(
            "| Seconds | Store s/min | Calls/min | Top methods (share) |\n|---|---:|---:|---|\n",
        );
        for m in mins {
            let top = m["profile"]["top"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .map(|x| {
                            format!(
                                "`{}` {}%",
                                x["method"].as_str().unwrap_or(""),
                                f(&x["share_pct"])
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let minutes =
                (m["to_s"].as_f64().unwrap_or(0.0) - m["from_s"].as_f64().unwrap_or(0.0)) / 60.0;
            let per_min = |v: &Value, digits: fn(f64) -> f64| {
                v.as_f64()
                    .filter(|_| minutes > 0.0)
                    .map_or("–".to_string(), |x| digits(x / minutes).to_string())
            };
            s.push_str(&format!(
                "| {}–{} | {} | {} | {} |\n",
                f(&m["from_s"]),
                f(&m["to_s"]),
                per_min(&m["profile"]["store_total_s"], round3),
                per_min(&m["profile"]["store_calls"], f64::round),
                top,
            ));
        }
        s.push_str("\n| Seconds | Pool in use | Idle | Waits | Wait ~p95 ms | Wait ~p99 ms | WAL bytes | Rows |\n");
        s.push_str("|---|---:|---:|---:|---:|---:|---:|---|\n");
        for m in mins {
            let g = &m["gauges"];
            s.push_str(&format!(
                "| {}–{} | {} | {} | {} | {} | {} | {} | {} |\n",
                f(&m["from_s"]),
                f(&m["to_s"]),
                f(&g["pool_in_use"]),
                f(&g["pool_idle"]),
                f(&g["pool_acquire"]["count"]),
                f(&g["pool_acquire"]["p95_ms"]),
                f(&g["pool_acquire"]["p99_ms"]),
                f(&g["wal_bytes"]),
                rows_text(&g["table_rows"]),
            ));
        }
    }
    s
}

fn rows_text(rows: &Value) -> String {
    rows.as_object()
        .map(|o| {
            o.iter()
                .map(|(t, n)| format!("{t} {}", f(n)))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "–".into())
}

fn summary_markdown(backend: &str, steps: &[Value]) -> String {
    let mut s = format!("# Soak summary ({backend})\n\n");
    s.push_str("| Agents | Calls/s | p50 ms | p95 ms | p99 ms | Errors | Timeouts | Wake p95 ms | Event p95 ms | RSS start→end MB | RSS growth | Max fds | Max PG conns | Busy/locked | Lost frames | Result |\n");
    s.push_str("|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|---|\n");
    for j in steps {
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {}→{} | {}% | {} | {} | {} | {} | {} |\n",
            f(&j["agents"]),
            f(&j["calls_per_s"]),
            f(&j["latency"]["p50_ms"]),
            f(&j["latency"]["p95_ms"]),
            f(&j["latency"]["p99_ms"]),
            f(&j["errors"]),
            f(&j["timeouts"]),
            f(&j["wake_lag"]["p95_ms"]),
            f(&j["event_lag"]["p95_ms"]),
            f(&j["rss"]["start_mb"]),
            f(&j["rss"]["end_mb"]),
            f(&j["rss"]["slope_pct"]),
            f(&j["max_fds"]),
            f(&j["max_pg_connections"]),
            f(&j["server_log"]["sqlite_busy_or_locked"]),
            f(&j["lagged_events"]),
            if j["pass"] == json!(true) {
                "pass".to_string()
            } else {
                format!(
                    "fail: {}",
                    j["fail_reasons"]
                        .as_array()
                        .map(|r| r
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("; "))
                        .unwrap_or_default()
                )
            }
        ));
    }
    s
}

// ------------------------------------------------------------------ main

/// The remote target from the flags and environment, checked against the guard and ready.
async fn remote_target(args: &Args, url: &str) -> Result<Target, String> {
    let ok = |what: &str, u: &str| check_target(what, u, args.staging, &args.staging_host);
    ok("--target-url", url)?;
    if let Some(m) = &args.metrics_url {
        ok("--metrics-url", m)?;
    }
    let pg_stat = args
        .pg_stat_url
        .clone()
        .or_else(|| std::env::var(PG_STAT_ENV).ok())
        .filter(|u| !u.trim().is_empty());
    if let Some(u) = &pg_stat {
        ok("--pg-stat-url", u)?;
    }
    let token = std::env::var(TOKEN_ENV)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| format!("--target-url needs the bearer token in {TOKEN_ENV}"))?;
    let base = url.trim_end_matches('/').to_string();
    let http = reqwest::Client::builder()
        .timeout(DIAG_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let ready = http
        .get(format!("{base}/readyz"))
        .send()
        .await
        .map_err(|e| format!("--target-url: {e}"))?;
    if !ready.status().is_success() {
        return Err(format!(
            "--target-url: /readyz answered HTTP {}",
            ready.status()
        ));
    }
    // The token must be one this server knows (never printed).
    let probe = http
        .get(format!("{base}/v1/settings"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| format!("--target-url: {e}"))?;
    if !probe.status().is_success() {
        return Err(format!(
            "--target-url: the {TOKEN_ENV} token was refused (HTTP {})",
            probe.status()
        ));
    }
    if args.metrics_url.is_none() {
        eprintln!(
            "soak: no --metrics-url: no server memory, descriptors or store profile will be recorded"
        );
    }
    Ok(Target {
        base,
        token,
        metrics: args.metrics_url.clone(),
        pid: None,
        wal: None,
        pg_stat: pg_stat.map(|u| (u, None)),
        // Unique to this run; each step appends its own number.
        ns: format!("r{}", &rand_hex()[..8]),
        remote: true,
    })
}

/// What the run drove, for the summary: the remote URL and the server's version.
async fn target_info(target: Option<&Target>) -> Value {
    let Some(t) = target else {
        return json!({"mode": "local"});
    };
    let version = match &t.metrics {
        Some(url) => scrape(&reqwest::Client::new(), url, Instant::now())
            .await
            .ok()
            .and_then(|s| s.version),
        None => None,
    };
    json!({
        "mode": "remote",
        "url": t.base,
        "namespace": t.ns,
        "server_version": version,
        "metrics": t.metrics.is_some(),
        "pg_stat": t.pg_stat.is_some(),
    })
}

async fn run(args: Args) -> Result<bool, String> {
    std::fs::create_dir_all(&args.out).map_err(|e| e.to_string())?;
    // An earlier run's summary must not be printed as this one's.
    for f in ["summary.md", "summary.json"] {
        let _ = std::fs::remove_file(args.out.join(f));
    }
    let remote = match &args.target_url {
        Some(url) => Some(remote_target(&args, url).await?),
        None => None,
    };
    let target = target_info(remote.as_ref()).await;
    if let Some(u) = &args.pg_url {
        let host = url::Url::parse(u)
            .map_err(|e| format!("--pg-url: {e}"))?
            .host_str()
            .map(str::to_string)
            .unwrap_or_default();
        if !is_loopback(&host) {
            return Err("refusing a non-loopback --pg-url".into());
        }
    }
    let mut steps = Vec::new();
    let mut best = None;
    for (i, &n) in args.ladder.iter().enumerate() {
        let label = format!("{}-n{n}", args.mode());
        let r = run_step(&args, remote.as_ref(), n, args.step_secs, &label, i).await?;
        if r.pass {
            best = Some(n);
        }
        steps.push(r.json);
        write_summary(&args, &target, &steps)?;
    }
    let mut ok = steps.iter().all(|s| s["pass"] == json!(true));
    if let Some(secs) = args.soak_secs {
        let n = if args.ladder.is_empty() {
            args.agents
                .ok_or("--soak-secs without --ladder needs --agents")?
        } else {
            best.ok_or("no ladder step met the target, so there is no soak level")?
        };
        let label = format!("{}-soak-n{n}", args.mode());
        let step = args.ladder.len();
        let r = run_step(&args, remote.as_ref(), n, secs, &label, step).await?;
        ok &= r.pass;
        steps.push(r.json);
        write_summary(&args, &target, &steps)?;
    }
    if let Some(n) = best {
        eprintln!("highest N that met the target: {n}");
    }
    Ok(ok)
}

/// The summary on stdout, so a Job's log holds it (`kubectl logs`): whatever steps finished,
/// however the run ended.
fn print_summary(out: &Path) {
    if let Ok(md) = std::fs::read_to_string(out.join("summary.md")) {
        println!("{md}");
    }
    if let Ok(j) = std::fs::read_to_string(out.join("summary.json")) {
        println!("```json\n{}\n```", j.trim_end());
    }
}

fn write_summary(args: &Args, target: &Value, steps: &[Value]) -> Result<(), String> {
    let slim: Vec<Value> = steps
        .iter()
        .map(|s| {
            let mut s = s.clone();
            if let Some(o) = s.as_object_mut() {
                o.remove("samples");
                o.remove("ops");
                o.remove("autonomy");
                o.remove("store_intervals");
                o.remove("store_drift");
            }
            s
        })
        .collect();
    std::fs::write(
        args.out.join("summary.json"),
        serde_json::to_string_pretty(&json!({
            "backend": args.mode(),
            "target": target,
            "machine": machine(),
            "steps": slim,
        }))
        .unwrap(),
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        args.out.join("summary.md"),
        summary_markdown(args.mode(), steps),
    )
    .map_err(|e| e.to_string())
}

/// The first `key: value` line's value in a `/proc` file such as `/proc/cpuinfo`.
fn proc_field(path: &str, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key).then(|| v.trim().to_string())
    })
}

fn machine() -> Value {
    let sysctl = |k: &str| {
        std::process::Command::new("sysctl")
            .args(["-n", k])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let (cpu, mem_bytes) = if cfg!(target_os = "linux") {
        (
            proc_field("/proc/cpuinfo", "model name"),
            // `MemTotal:       14302432 kB`
            proc_field("/proc/meminfo", "MemTotal").and_then(|v| {
                let kb = v.trim_end_matches("kB").trim().parse::<u64>().ok()?;
                Some(kb * 1024)
            }),
        )
    } else {
        (
            sysctl("machdep.cpu.brand_string"),
            sysctl("hw.memsize").and_then(|s| s.parse::<u64>().ok()),
        )
    };
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    json!({
        "cpu": cpu,
        "cores": std::thread::available_parallelism().map(|n| n.get()).ok(),
        "mem_bytes": mem_bytes,
        "os": std::env::consts::OS,
        // In a container: the pod's limits, and the node it runs on (set by the Job).
        "cgroup": cgroup_limits(Path::new("/sys/fs/cgroup")),
        "node_type": env("NODE_TYPE"),
        "node_name": env("NODE_NAME"),
    })
}

/// The memory and CPU limits of this process's cgroup (v2, else v1) under `root`; `None`
/// when no cgroup file is readable (not in a container, or not Linux).
fn cgroup_limits(root: &Path) -> Option<Value> {
    let read = |p: &str| {
        std::fs::read_to_string(root.join(p))
            .ok()
            .map(|s| s.trim().to_string())
    };
    // `max` (or v1's huge sentinel) is no limit.
    let bytes = |s: String| {
        s.parse::<u64>()
            .ok()
            .filter(|b| *b < (1 << 62))
            .map(Value::from)
            .unwrap_or(Value::Null)
    };
    let cpus = |quota: i64, period: i64| {
        if quota > 0 && period > 0 {
            json!(round3(quota as f64 / period as f64))
        } else {
            Value::Null
        }
    };
    if let Some(cpu_max) = read("cpu.max").or_else(|| read("memory.max").map(|_| String::new())) {
        // cgroup v2: `cpu.max` is `<quota|max> <period>`.
        let mut parts = cpu_max.split_whitespace();
        let quota = parts.next().and_then(|q| q.parse().ok()).unwrap_or(-1);
        let period = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        return Some(json!({
            "version": 2,
            "memory_max_bytes": read("memory.max").map_or(Value::Null, bytes),
            "cpu_limit_cores": cpus(quota, period),
        }));
    }
    let mem = read("memory/memory.limit_in_bytes");
    let quota = read("cpu/cpu.cfs_quota_us").and_then(|q| q.parse().ok());
    let period = read("cpu/cpu.cfs_period_us").and_then(|p| p.parse().ok());
    if mem.is_none() && quota.is_none() {
        return None;
    }
    Some(json!({
        "version": 1,
        "memory_max_bytes": mem.map_or(Value::Null, bytes),
        "cpu_limit_cores": cpus(quota.unwrap_or(-1), period.unwrap_or(0)),
    }))
}

/// Flags that do not fit the mode (local or `--target-url`).
fn check_mode(args: &Args) -> Result<(), String> {
    if args.target_url.is_some() {
        for (set, flag) in [
            (args.pg_url.is_some(), "--pg-url"),
            (args.axl_bin.is_some(), "--axl-bin"),
        ] {
            if set {
                return Err(format!(
                    "{flag} is for local mode; --target-url drives an existing server"
                ));
            }
        }
        return Ok(());
    }
    for (set, flag) in [
        (args.metrics_url.is_some(), "--metrics-url"),
        (args.pg_stat_url.is_some(), "--pg-stat-url"),
        (args.staging, "--staging"),
        (!args.staging_host.is_empty(), "--staging-host"),
    ] {
        if set {
            return Err(format!("{flag} needs --target-url"));
        }
    }
    if args.backend == "postgres" && args.pg_url.is_none() {
        return Err("--backend postgres needs --pg-url".into());
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = Args::parse();
    if args.ladder.is_empty() && args.soak_secs.is_none() {
        eprintln!("soak: pass --ladder and/or --soak-secs (with --agents)");
        return ExitCode::from(2);
    }
    if let Err(e) = check_mode(&args) {
        eprintln!("soak: {e}");
        return ExitCode::from(2);
    }
    raise_nofile();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        kill_server();
        prev(info);
    }));
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    let workers = args.workers.unwrap_or((cores / 2).clamp(1, 4));
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("soak: {e}");
            return ExitCode::FAILURE;
        }
    };
    let out = args.out.clone();
    let code = rt.block_on(async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            r = run(args) => match r {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(1),
                Err(e) => { eprintln!("soak: {e}"); ExitCode::FAILURE }
            },
            _ = tokio::signal::ctrl_c() => { eprintln!("soak: interrupted"); ExitCode::from(130) }
            _ = term.recv() => { eprintln!("soak: terminated"); ExitCode::from(143) }
        }
    });
    kill_server();
    print_summary(&out);
    let pending = PG_CLEANUP.lock().unwrap().take();
    if let Some((admin, name)) = pending {
        rt.block_on(async {
            if let Ok(pool) = pg_admin(&admin).await {
                let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
                )))
                .execute(&pool)
                .await;
            }
        });
    }
    rt.shutdown_timeout(Duration::from_secs(2));
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval(from_s: f64, to_s: f64, calls: f64, secs: f64) -> Value {
        json!({
            "from_s": from_s,
            "to_s": to_s,
            "methods": { "m": [calls, secs] },
        })
    }

    fn guard(url: &str, staging: bool, hosts: &[&str]) -> Result<String, String> {
        let hosts: Vec<String> = hosts.iter().map(|h| h.to_string()).collect();
        check_target("--target-url", url, staging, &hosts)
    }

    #[test]
    fn the_guard_refuses_production_whatever_the_flags() {
        for url in [
            "https://axle.cac-1.reyem.tech",
            "https://AXLE.cac-1.reyem.tech./mcp",
            "http://axle.cac-1.reyem.tech:7420",
        ] {
            let e = guard(url, true, &["axle.cac-1.reyem.tech"]).unwrap_err();
            assert!(e.contains("production"), "{url}: {e}");
        }
    }

    #[test]
    fn the_guard_takes_loopback_without_staging() {
        for url in [
            "http://127.0.0.1:7420",
            "http://localhost:7420",
            "http://[::1]:7420",
        ] {
            assert!(guard(url, false, &[]).is_ok(), "{url}");
        }
    }

    #[test]
    fn the_guard_needs_staging_for_in_cluster_and_named_hosts() {
        for (url, hosts) in [
            ("http://axle.axle-soak.svc:7420", &[][..]),
            ("http://axle.axle-soak.svc.cluster.local:7420", &[][..]),
            (
                "https://axle-staging.example.com",
                &["axle-staging.example.com"][..],
            ),
        ] {
            let e = guard(url, false, hosts).unwrap_err();
            assert!(e.contains("--staging"), "{url}: {e}");
            assert!(guard(url, true, hosts).is_ok(), "{url}");
        }
    }

    #[test]
    fn the_guard_refuses_other_hosts_even_with_staging() {
        for url in [
            "https://example.com",
            "http://10.0.0.5:7420",
            "http://axle.svc.example.com",
            "https://axle-staging.example.com.evil.test",
            "not a url",
            "file:///tmp/x",
        ] {
            assert!(
                guard(url, true, &["axle-staging.example.com"]).is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn remote_names_are_unique_per_namespace_and_local_ones_unchanged() {
        assert_eq!(project_key("", 3), "github.com/axl-soak/team-3");
        assert_eq!(host_name("", 7), "soak-7");
        assert_eq!(
            project_key("rabc-s1", 3),
            "github.com/axl-soak/rabc-s1-team-3"
        );
        assert_ne!(project_key("rabc-s1", 3), project_key("rabc-s2", 3));
        assert_eq!(host_name("rabc-s1", 7), "soak-rabc-s1-7");
    }

    #[test]
    fn process_gauges_and_version_are_read_from_a_scrape() {
        let body = "# TYPE axl_process_resident_memory_bytes gauge\n\
                    axl_process_resident_memory_bytes 52428800\n\
                    axl_process_open_fds 42\n\
                    axl_build_info{version=\"0.2.5\"} 1\n# EOF\n";
        let s = parse_scrape(body, 0.0);
        assert_eq!(s.rss_bytes, Some(52_428_800.0));
        assert_eq!(s.open_fds, Some(42.0));
        assert_eq!(s.version.as_deref(), Some("0.2.5"));
    }

    #[test]
    fn rss_must_cover_the_window_to_be_judged() {
        let at = |t_s: f64, rss_kb: u64| Sample {
            t_s,
            rss_kb,
            ..Default::default()
        };
        let full: Vec<Sample> = (0..=120).map(|i| at(f64::from(i) * 5.0, 50_000)).collect();
        assert!(rss_covers(&full, 600.0));
        // Readings only in the first minute.
        let early: Vec<Sample> = (0..=120)
            .map(|i| at(f64::from(i) * 5.0, if i < 12 { 50_000 } else { 0 }))
            .collect();
        assert!(!rss_covers(&early, 600.0));
        // Readings at both ends but missing in most of the middle.
        let gappy: Vec<Sample> = (0..=120)
            .map(|i| {
                at(
                    f64::from(i) * 5.0,
                    if i < 10 || i > 115 { 50_000 } else { 0 },
                )
            })
            .collect();
        assert!(!rss_covers(&gappy, 600.0));
        assert!(!rss_covers(&[], 600.0));
    }

    #[test]
    fn cgroup_limits_read_v2_and_v1_files() {
        let dir = std::env::temp_dir().join(format!("soak-cgroup-{}", rand_hex()));
        std::fs::create_dir_all(dir.join("v2")).unwrap();
        std::fs::write(dir.join("v2/memory.max"), "1073741824\n").unwrap();
        std::fs::write(dir.join("v2/cpu.max"), "150000 100000\n").unwrap();
        let v2 = cgroup_limits(&dir.join("v2")).unwrap();
        assert_eq!(v2["memory_max_bytes"], json!(1_073_741_824u64));
        assert_eq!(v2["cpu_limit_cores"], json!(1.5));
        std::fs::write(dir.join("v2/memory.max"), "max\n").unwrap();
        std::fs::write(dir.join("v2/cpu.max"), "max 100000\n").unwrap();
        let open = cgroup_limits(&dir.join("v2")).unwrap();
        assert_eq!(open["memory_max_bytes"], Value::Null);
        assert_eq!(open["cpu_limit_cores"], Value::Null);
        std::fs::create_dir_all(dir.join("v1/memory")).unwrap();
        std::fs::create_dir_all(dir.join("v1/cpu")).unwrap();
        std::fs::write(dir.join("v1/memory/memory.limit_in_bytes"), "536870912").unwrap();
        std::fs::write(dir.join("v1/cpu/cpu.cfs_quota_us"), "50000").unwrap();
        std::fs::write(dir.join("v1/cpu/cpu.cfs_period_us"), "100000").unwrap();
        let v1 = cgroup_limits(&dir.join("v1")).unwrap();
        assert_eq!(v1["version"], json!(1));
        assert_eq!(v1["memory_max_bytes"], json!(536_870_912u64));
        assert_eq!(v1["cpu_limit_cores"], json!(0.5));
        assert!(cgroup_limits(&dir.join("none")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_rates_divide_by_covered_time_not_by_interval_count() {
        // 5 s intervals: 10 calls and 0.5 s each is 120 calls and 6 s per minute.
        let five: Vec<Interval> = (0..12)
            .map(|i| {
                let t = f64::from(i) * 5.0;
                Interval::from_json(&interval(t, t + 5.0, 10.0, 0.5)).unwrap()
            })
            .collect();
        let r = window_rates(&five, 0.0, 60.0).unwrap();
        assert_eq!(r["m"], (120.0, 6.0));
        // A missed scrape: one 120 s interval holding two minutes' worth reads the same
        // rate as two 60 s intervals.
        let uneven: Vec<Interval> = [
            interval(0.0, 60.0, 60.0, 3.0),
            interval(60.0, 180.0, 120.0, 6.0),
        ]
        .iter()
        .map(|v| Interval::from_json(v).unwrap())
        .collect();
        let r = window_rates(&uneven, 0.0, 200.0).unwrap();
        assert_eq!(r["m"], (60.0, 3.0));
        assert!(window_rates(&uneven, 500.0, 600.0).is_none());
    }

    #[test]
    fn drift_compares_thirds_of_the_time_with_uneven_intervals() {
        // 9 minutes at 60 calls/min. The early third (0-180 s) runs at 0.06 s/min of store
        // time; the late third (360-540 s) at 0.6 s/min, and its scrapes are uneven (one
        // missed: a 120 s interval) and part of it at 5 s spacing.
        let mut v = vec![
            interval(0.0, 60.0, 60.0, 0.06),
            interval(60.0, 180.0, 120.0, 0.12),
            interval(180.0, 360.0, 180.0, 1.0),
            interval(360.0, 480.0, 120.0, 1.2),
        ];
        for i in 0..12 {
            let t = 480.0 + f64::from(i) * 5.0;
            v.push(interval(t, t + 5.0, 5.0, 0.05));
        }
        let d = store_drift(&Value::Array(v));
        let top = &d["top"][0];
        assert_eq!(top["method"], "m");
        assert_eq!(top["early_calls_per_min"], json!(60.0));
        assert_eq!(top["late_calls_per_min"], json!(60.0));
        assert_eq!(top["early_s_per_min"], json!(0.06));
        assert_eq!(top["late_s_per_min"], json!(0.6));
        assert_eq!(top["early_mean_ms"], json!(1.0));
        assert_eq!(top["late_mean_ms"], json!(10.0));
        assert_eq!(d["early_window_s"], json!([0.0, 180.0]));
        assert_eq!(d["late_window_s"], json!([360.0, 540.0]));
        // Under 6 minutes there is no drift.
        assert_eq!(
            store_drift(&Value::Array(vec![interval(0.0, 300.0, 1.0, 1.0)])),
            Value::Null
        );
    }
}
