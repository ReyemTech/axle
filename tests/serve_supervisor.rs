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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_runs_a_web_and_a_worker_process_that_share_events() {
    let dir = temp_dir();
    let db = format!("sqlite://{}", dir.join("axl.db").display());
    let (web_port, worker_port) = (free_port(), free_port());
    let mut child = Command::new(env!("CARGO_BIN_EXE_axl"))
        .arg("serve")
        .env_clear()
        .env("HOME", &dir)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("DATABASE_URL", &db)
        .env("AXL_BIND", format!("127.0.0.1:{web_port}"))
        .env("AXL_WORKER_BIND", format!("127.0.0.1:{worker_port}"))
        .env("AXL_UI_AUTH", "none")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let server = Server(child);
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
    let worker = format!("http://127.0.0.1:{worker_port}");
    wait_ready(&format!("{web}/readyz")).await;
    wait_ready(&format!("{worker}/readyz")).await;

    // Each answers as its role; the web child reports its worker, which leads.
    let (_, body) = get(&format!("{worker}/readyz"), Some("application/json"))
        .await
        .unwrap();
    let worker_ready: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(worker_ready["role"], "worker", "{worker_ready}");
    assert_eq!(worker_ready["leader"], true, "{worker_ready}");
    let (_, body) = get(&format!("{web}/readyz"), Some("application/json"))
        .await
        .unwrap();
    let web_ready: serde_json::Value = serde_json::from_str(&body).unwrap();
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

    {
        let log = log.lock().unwrap();
        assert!(log.iter().any(|l| l.starts_with("[web] axl:")), "{log:?}");
        assert!(
            log.iter().any(|l| l.starts_with("[worker] axl:")),
            "{log:?}"
        );
        assert!(
            log.iter().any(|l| l.starts_with("axl: supervisor:")),
            "{log:?}"
        );
    }

    // SIGTERM stops both children and the supervisor exits 0.
    let mut server = server;
    let pid = server.0.id() as libc::pid_t;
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
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(status.success(), "{status:?}");
    assert!(
        get(&format!("{web}/healthz"), None).await.is_none(),
        "web still up"
    );
    assert!(
        get(&format!("{worker}/healthz"), None).await.is_none(),
        "worker still up"
    );
}
