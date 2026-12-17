//! `axl serve` (role all) on a SQLite file runs a web and a worker child process: both
//! answer, their lines carry `[web]` / `[worker]`, `/readyz` JSON on the web port reports
//! the worker, an event another process publishes on the same file reaches the web child's
//! `/ui/live` stream (the path a worker's events take), and SIGTERM stops everything.
#![cfg(unix)]

use std::io::BufRead;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axle::clock::SystemClock;
use axle::events::{Event, EventBus};
use axle::store::Store;
use axle::store::sqlite::SqliteStore;

fn temp_dir() -> PathBuf {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).unwrap();
    let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("axl-serve-supervisor-{suffix}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Kills the supervisor (and so, through their stdin, its children) if the test fails.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn get(url: &str, accept: Option<&str>) -> Option<(u16, String)> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let mut req = client.get(url);
    if let Some(accept) = accept {
        req = req.header("accept", accept);
    }
    let res = req.send().await.ok()?;
    let status = res.status().as_u16();
    Some((status, res.text().await.ok()?))
}

async fn wait_ready(url: &str) {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some((200, _)) = get(url, None).await {
            return;
        }
        assert!(Instant::now() < deadline, "{url} never turned ready");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A running `axl serve` (role all) and its stderr lines.
struct Running {
    server: Server,
    db: String,
    log: Arc<Mutex<Vec<String>>>,
    web: String,
}

/// Starts `axl serve` on a fresh SQLite file with `AXL_BIND=127.0.0.1:<web_port>` and
/// `env`, and waits until the web child is ready.
async fn start(web_port: u16, env: &[(&str, String)]) -> Running {
    let dir = temp_dir();
    let db = format!("sqlite://{}", dir.join("axl.db").display());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axl"));
    cmd.arg("serve")
        .env_clear()
        .env("HOME", &dir)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("DATABASE_URL", &db)
        .env("AXL_BIND", format!("127.0.0.1:{web_port}"))
        .env("AXL_UI_AUTH", "none")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let log = log.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr)
                .lines()
                .map_while(Result::ok)
            {
                log.lock().unwrap().push(line);
            }
        });
    }
    let web = format!("http://127.0.0.1:{web_port}");
    wait_ready(&format!("{web}/readyz")).await;
    Running {
        server: Server(child),
        db,
        log,
        web,
    }
}

impl Running {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// The web child's JSON readiness once it reports a ready worker.
    async fn worker_ready(&self, within: Duration) -> serde_json::Value {
        let deadline = Instant::now() + within;
        loop {
            if let Some((200, body)) =
                get(&format!("{}/readyz", self.web), Some("application/json")).await
            {
                let ready: serde_json::Value = serde_json::from_str(&body).unwrap();
                if ready["worker"]["status"] == "ok" {
                    return ready;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the worker never turned ready: {:?}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Where the worker child says it listens.
    fn worker_url(&self) -> String {
        let log = self.log();
        let addr = log
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix("[worker] axl: starting on http://"))
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("no worker address in {log:?}"));
        format!("http://{addr}")
    }

    /// SIGTERM to the supervisor: its exit status and how long it took.
    async fn stop(self) -> (std::process::ExitStatus, Duration, Vec<String>) {
        let mut server = self.server;
        let pid = server.0.id() as libc::pid_t;
        let started = Instant::now();
        // SAFETY: signalling the child this test spawned and has not reaped.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = server.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the supervisor did not stop");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let took = started.elapsed();
        // The reader thread may still be draining the last lines.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let log = self.log.lock().unwrap().clone();
        (status, took, log)
    }
}

/// Two free ports next to each other (`p`, `p + 1`).
fn adjacent_free_ports() -> (u16, u16) {
    for _ in 0..200 {
        let a = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = a.local_addr().unwrap().port();
        if p < u16::MAX && std::net::TcpListener::bind(("127.0.0.1", p + 1)).is_ok() {
            return (p, p + 1);
        }
    }
    panic!("no two adjacent free ports");
}

/// A stop by SIGTERM is graceful: well inside the 12 s grace, exit 0, nothing killed.
fn assert_graceful(status: std::process::ExitStatus, took: Duration, log: &[String]) {
    assert!(status.success(), "{status:?} {log:?}");
    assert!(took < Duration::from_secs(8), "took {took:?}: {log:?}");
    assert!(
        !log.iter().any(|l| l.contains("did not stop")),
        "a child was killed: {log:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_runs_a_web_and_a_worker_process_that_share_events() {
    let (web_port, worker_port) = (free_port(), free_port());
    let run = start(
        web_port,
        &[("AXL_WORKER_BIND", format!("127.0.0.1:{worker_port}"))],
    )
    .await;
    let web = run.web.clone();
    let worker = format!("http://127.0.0.1:{worker_port}");
    wait_ready(&format!("{worker}/readyz")).await;
    // Each answers as its role; the web child reports its worker, which leads.
    let (_, body) = get(&format!("{worker}/readyz"), Some("application/json"))
        .await
        .unwrap();
    let worker_ready: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(worker_ready["role"], "worker", "{worker_ready}");
    assert_eq!(worker_ready["leader"], true, "{worker_ready}");
    let web_ready = run.worker_ready(Duration::from_secs(30)).await;
    assert_eq!(web_ready["role"], "web", "{web_ready}");
    assert_eq!(web_ready["worker"]["status"], "ok", "{web_ready}");
    assert_eq!(web_ready["worker"]["role"], "worker", "{web_ready}");
    // The worker serves no API.
    assert_eq!(
        get(&format!("{worker}/ui/"), None).await.map(|r| r.0),
        Some(404)
    );

    // An event published on the same file by another process reaches the web child's UI
    // stream: the worker's events take this path (outbox row, then the web child's poll).
    let client = reqwest::Client::new();
    let mut live = client
        .get(format!("{web}/ui/live"))
        .header("accept", "text/event-stream")
        .send()
        .await
        .unwrap();
    assert_eq!(live.status().as_u16(), 200);
    let db = run.db.clone();
    let store: Arc<dyn Store> = Arc::new(SqliteStore::connect(&db).await.unwrap());
    let bus = EventBus::new(store, Arc::new(SystemClock));
    bus.wait_relay_ready().await;
    // Let the stream subscribe before publishing.
    tokio::time::sleep(Duration::from_millis(300)).await;
    bus.publish(Event::EngineActivity {
        enqueued: 1,
        finished: 0,
        failed: 0,
    })
    .await
    .unwrap();
    let mut seen = String::new();
    let got = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(chunk)) = live.chunk().await {
            seen.push_str(&String::from_utf8_lossy(&chunk));
            if seen.contains("event: engine") {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(got, Ok(true), "no engine frame on /ui/live: {seen}");
    drop(live);

    let log = run.log();
    assert!(log.iter().any(|l| l.starts_with("[web] axl:")), "{log:?}");
    assert!(
        log.iter().any(|l| l.starts_with("[worker] axl:")),
        "{log:?}"
    );
    assert!(
        log.iter().any(|l| l.starts_with("axl: supervisor:")),
        "{log:?}"
    );

    // SIGTERM stops both children at once (the stdin pipe and the signal), and the
    // supervisor exits 0.
    let (status, took, log) = run.stop().await;
    assert_graceful(status, took, &log);
    assert!(
        get(&format!("{web}/healthz"), None).await.is_none(),
        "web still up"
    );
    assert!(
        get(&format!("{worker}/healthz"), None).await.is_none(),
        "worker still up"
    );
}

/// By default the worker takes a free loopback port and the web child learns it: a metrics
/// listener on the web port + 1 is no obstacle, and the web `/metrics` carries the worker's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_worker_picks_a_free_port_beside_a_metrics_listener_on_the_next_one() {
    let (web_port, metrics_port) = adjacent_free_ports();
    let run = start(
        web_port,
        &[("AXL_METRICS_BIND", format!("127.0.0.1:{metrics_port}"))],
    )
    .await;
    let ready = run.worker_ready(Duration::from_secs(30)).await;
    assert_eq!(ready["worker"]["role"], "worker", "{ready}");
    let worker = run.worker_url();
    assert_ne!(worker, format!("http://127.0.0.1:{metrics_port}"));
    let (status, metrics) = get(&format!("http://127.0.0.1:{metrics_port}/metrics"), None)
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert!(metrics.contains("role=\"worker\""), "{metrics}");
    assert!(metrics.contains("role=\"web\""), "{metrics}");
    let (status, took, log) = run.stop().await;
    assert_graceful(status, took, &log);
}

/// Two supervised servers on adjacent ports (`:7420` and `:7421`, say) both run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_servers_on_adjacent_ports_both_run_their_workers() {
    let (a, b) = adjacent_free_ports();
    let first = start(a, &[]).await;
    let second = start(b, &[]).await;
    first.worker_ready(Duration::from_secs(30)).await;
    second.worker_ready(Duration::from_secs(30)).await;
    assert_ne!(first.worker_url(), second.worker_url());
    for run in [first, second] {
        let (status, took, log) = run.stop().await;
        assert_graceful(status, took, &log);
    }
}

/// `AXL_WORKER_BIND` with port 0: the web child learns the port the worker got.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_bind_on_port_zero_is_resolved() {
    let run = start(
        free_port(),
        &[("AXL_WORKER_BIND", "127.0.0.1:0".to_string())],
    )
    .await;
    run.worker_ready(Duration::from_secs(30)).await;
    let worker = run.worker_url();
    assert!(!worker.ends_with(":0"), "{worker}");
    let (status, _) = get(&format!("{worker}/readyz"), None).await.unwrap();
    assert_eq!(status, 200);
    let (status, took, log) = run.stop().await;
    assert_graceful(status, took, &log);
}

/// A worker whose serve fails (its fixed port is taken) exits, is restarted with backoff,
/// and comes up once the port is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_worker_exits_and_is_restarted() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let run = start(
        free_port(),
        &[("AXL_WORKER_BIND", format!("127.0.0.1:{port}"))],
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !run
        .log()
        .iter()
        .any(|l| l.contains("supervisor: worker exited with status"))
    {
        assert!(
            Instant::now() < deadline,
            "the worker did not exit: {:?}",
            run.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        run.log().iter().any(|l| l.contains("restarting in")),
        "{:?}",
        run.log()
    );
    drop(taken);
    run.worker_ready(Duration::from_secs(30)).await;
    let (status, took, log) = run.stop().await;
    assert_graceful(status, took, &log);
}
