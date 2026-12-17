//! `axl bridge` switching to a newly installed `axl` in place (`bridge::reexec`): the real
//! binary, started from a temp `bin/axl`, driven over its stdio pipes by an rmcp client
//! against a server on a random port. The "new install" is a wrapper script that reports
//! another version for `--version` and execs the same test binary for anything else.

use crate::common;

use std::future::IntoFuture;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::{AppState, router};
use axle::store::Store;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use common::fake_bin::fake_script;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("axle-reexec-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A client that reports each `notifications/tools/list_changed`.
#[derive(Clone)]
struct Client {
    changed: mpsc::UnboundedSender<()>,
}

impl ClientHandler for Client {
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let _ = self.changed.send(());
    }

    fn get_info(&self) -> ClientConfig {
        ClientConfig::default()
    }
}

/// A real server on a random port, and `home`'s token for it.
async fn live_server(store: Arc<dyn Store>, home: &Path) -> String {
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store, Arc::new(SystemClock), config);
    let token = state.auth.create("bridge").await.unwrap().1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, router(state)).into_future());
    let token_file = home.join(".axl").join("token");
    std::fs::create_dir_all(token_file.parent().unwrap()).unwrap();
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    server
}

/// `bin/axl` (and `bin/axl-real`) as symlinks to the test binary: creating a symlink opens
/// nothing for writing, so no `ETXTBSY`.
fn install_bin(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["axl", "axl-real"] {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_axl"), bin.join(name)).unwrap();
    }
    bin.join("axl")
}

/// Replaces `bin/axl` the way an installer does (a rename over it) with a wrapper whose
/// `--version` is 99.0.0 and which runs `bin/axl-real` for anything else.
fn install_new_version(axl: &Path) {
    let script = fake_script(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"axl 99.0.0\"; exit 0; fi\n\
         exec \"$(dirname \"$0\")/axl-real\" \"$@\"\n",
    );
    let next = axl.with_file_name("axl.next");
    std::os::unix::fs::symlink(script, &next).unwrap();
    std::fs::rename(&next, axl).unwrap();
}

struct Bridge {
    child: Child,
    client: RunningService<RoleClient, Client>,
    changed: mpsc::UnboundedReceiver<()>,
}

async fn spawn(axl: &Path, cwd: &Path, env: &[(&str, &str)]) -> Bridge {
    let mut cmd = Command::new(axl);
    cmd.args(["bridge", "--harness", "test-harness"])
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("AXL_OPENCODE_BIN", "/nonexistent/opencode")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    let (tx, changed) = mpsc::unbounded_channel();
    let client = Client { changed: tx }
        .serve((stdout, stdin))
        .await
        .expect("initialize the bridge over stdio");
    Bridge {
        child,
        client,
        changed,
    }
}

async fn whoami(peer: &rmcp::Peer<RoleClient>) -> Result<String, String> {
    let r = peer
        .call_tool(CallToolRequestParams::new("whoami"))
        .await
        .map_err(|e| e.to_string())?;
    let text: String = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect();
    if r.is_error == Some(true) {
        return Err(text);
    }
    let me: Value = serde_json::from_str(&text).map_err(|e| format!("{e}: {text}"))?;
    Ok(me["session"].as_str().unwrap_or_default().to_string())
}

/// The command line process `pid` runs now.
fn args_of(pid: u32) -> String {
    let out = std::process::Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

impl Bridge {
    async fn close(mut self) -> String {
        self.client.cancel().await.unwrap();
        let status = tokio::time::timeout(Duration::from_secs(10), self.child.wait())
            .await
            .expect("bridge exits after stdin closes")
            .unwrap();
        assert!(status.success());
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        stderr
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_switches_to_a_new_install_in_place() {
    let (store, _db) = common::sqlite_store().await;
    let home = TempDir::new();
    let server = live_server(store.clone(), &home.0).await;
    let work = TempDir::new();
    let axl = install_bin(&work.0);
    let mut bridge = spawn(
        &axl,
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_BRIDGE_REEXEC_POLL_MS", "200"),
            ("AXL_BRIDGE_REEXEC_MIN_AGE_MS", "0"),
        ],
    )
    .await;
    let pid = bridge.child.id().unwrap();
    let peer = bridge.client.peer().clone();
    let tools = peer.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|t| t.name == "whoami"));
    let session = whoami(&peer).await.unwrap();
    assert!(!args_of(pid).contains("axl-real"), "{}", args_of(pid));

    // Calls keep coming while the switch happens: none may be lost.
    let caller = {
        let peer = peer.clone();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..40 {
                seen.push(whoami(&peer).await);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            seen
        })
    };
    install_new_version(&axl);

    if tokio::time::timeout(Duration::from_secs(8), bridge.changed.recv())
        .await
        .is_err()
    {
        let _ = bridge.child.start_kill();
        let mut stderr = String::new();
        let _ = bridge
            .child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await;
        panic!("no notifications/tools/list_changed after the switch; stderr:\n{stderr}");
    }
    // The same process, now running the new install (the wrapper exec'd `axl-real`).
    assert!(args_of(pid).contains("axl-real"), "{}", args_of(pid));
    assert_eq!(bridge.child.id(), Some(pid));
    assert!(
        bridge.child.try_wait().unwrap().is_none(),
        "the bridge never exited"
    );

    for (i, r) in caller.await.unwrap().into_iter().enumerate() {
        assert_eq!(r.as_deref(), Ok(session.as_str()), "call {i}");
    }
    // Over the same pipes: the tools, and the same Axle session.
    let tools = peer.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|t| t.name == "whoami"));
    assert_eq!(whoami(&peer).await.unwrap(), session);
    let sessions = store.list_sessions(None).await.unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "no second session registered: {sessions:?}"
    );
    assert_eq!(sessions[0].1.id.to_string(), session);
    // The resume file is read once and gone.
    let resume = home.0.join(format!(".axl/sessions/{pid}.resume.json"));
    assert!(!resume.exists());

    let stderr = bridge.close().await;
    assert!(stderr.contains("switching the bridge in place"), "{stderr}");
    assert!(stderr.contains("bridge switched in place from"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_stays_put_when_the_switch_is_off() {
    let (store, _db) = common::sqlite_store().await;
    let home = TempDir::new();
    let server = live_server(store, &home.0).await;
    let work = TempDir::new();
    let axl = install_bin(&work.0);
    let mut bridge = spawn(
        &axl,
        &work.0,
        &[
            ("HOME", home.0.to_str().unwrap()),
            ("AXL_SERVER_URL", server.as_str()),
            ("AXL_BRIDGE_AUTO_REEXEC", "off"),
            ("AXL_BRIDGE_REEXEC_POLL_MS", "100"),
            ("AXL_BRIDGE_REEXEC_MIN_AGE_MS", "0"),
        ],
    )
    .await;
    let pid = bridge.child.id().unwrap();
    let peer = bridge.client.peer().clone();
    let session = whoami(&peer).await.unwrap();
    install_new_version(&axl);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(bridge.changed.try_recv().is_err(), "no switch");
    assert!(!args_of(pid).contains("axl-real"), "{}", args_of(pid));
    assert_eq!(whoami(&peer).await.unwrap(), session);
    let stderr = bridge.close().await;
    assert!(!stderr.contains("switching"), "{stderr}");
}
