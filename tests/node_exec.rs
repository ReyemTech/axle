//! The node daemon end to end (plan §11, `node_exec`): `axl node enroll` with a code minted
//! by the server, then `axl node run` against an in-process server, with fake `claude` and
//! `git` on `PATH` (the real harnesses never run). Covers the run's env, the token on stdin
//! and not argv, masking, the summary, the auth re-probe, cancel killing the group, and a
//! crashed executor reported by the daemon.

use crate::common;

use std::future::IntoFuture;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::domain::{EnrollmentPurpose, FleetRunId, SessionId};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask};
use axle::store::sqlite::SqliteStore;
use axle::store::{FleetRun, RunStatus};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-node-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The fake `claude`: `--version` and `auth status` answer as 2.1.351 signed in (until a
/// `signed-out` file appears); a run does what the `mode` file says.
const CLAUDE: &str = r#"#!/bin/sh
d="$(dirname "$0")"
case "$1" in
  --version) echo "2.1.351 (Claude Code)"; exit 0 ;;
  auth) [ -f "$d/signed-out" ] && exit 1; exit 0 ;;
esac
{
  echo "AXL_TOKEN=$AXL_TOKEN"
  echo "AXL_HOST=$AXL_HOST"
  echo "AXL_FLEET_RUN=$AXL_FLEET_RUN"
  echo "AXL_SERVER_URL=$AXL_SERVER_URL"
  echo "PARENT=$(ps -o args= -p $PPID)"
  echo "STDIN=$(wc -c < /dev/stdin | tr -d ' ')"
} > "$d/claude.env"
printf '%s\n' "$@" > "$d/claude.argv"
mode="$(cat "$d/mode" 2>/dev/null)"
case "$mode" in
  auth)
    touch "$d/signed-out"
    echo '{"type":"result","result":"Not logged in · Please run /login","is_error":true}'
    exit 1 ;;
  sleep)
    echo $$ > "$d/claude.pid"
    exec sleep 60 ;;
  crash)
    kill -9 $PPID
    exit 0 ;;
  background)
    sleep 60 &
    echo $! > "$d/bg.pid"
    echo '{"type":"result","result":"left one behind","is_error":false}'
    exit 0 ;;
esac
echo "the token is $AXL_TOKEN"
echo '{"type":"result","result":"did the work","is_error":false}'
echo '{"type":"system","subtype":"ui_status"}'
"#;

/// The fake `git`: `clone` makes an empty repository; everything else is the real git.
const GIT: &str = r#"#!/bin/sh
if [ "$1" = clone ]; then
  for a; do last="$a"; done
  exec /usr/bin/git init -q "$last"
fi
exec /usr/bin/git "$@"
"#;

struct Node {
    state: AppState,
    home: TempDir,
    bin: PathBuf,
    daemon: Option<std::process::Child>,
    task: axle::domain::TaskId,
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            // SAFETY: plain signal to our own child.
            unsafe { libc::kill(d.id() as i32, libc::SIGTERM) };
            let _ = d.wait();
        }
    }
}

impl Node {
    /// A server, a GitHub project task, and this machine enrolled through `axl node enroll`.
    async fn new() -> Self {
        let opts: SqliteConnectOptions = "sqlite::memory:".parse().unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts.foreign_keys(true))
            .await
            .unwrap();
        let store = Arc::new(SqliteStore::from_pool(pool).await.unwrap());
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            _ => None,
        })
        .unwrap();
        let state = AppState::new(store, Arc::new(SystemClock), config);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, router(state.clone())).into_future());

        let (token, _) = state.auth.create("mac").await.unwrap();
        let creator = IdentityService::resolve(
            &*state.store,
            &*state.clock,
            IdentityInput {
                project_key: Some("github.com/acme/web".into()),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token,
            },
        )
        .await
        .unwrap();
        let task = state
            .tasks
            .create(
                Caller::Agent(&creator),
                NewTask {
                    project_id: creator.project.as_ref().unwrap().id,
                    title: "ship it".into(),
                    requires_plan: Some(false),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();

        let home = TempDir::new();
        let bin = home.0.join("bin");
        common::fake_bin::fake_bin(&bin, "claude", CLAUDE);
        common::fake_bin::fake_bin(&bin, "git", GIT);
        let code = state
            .enroll
            .issue_code_for("mini", EnrollmentPurpose::Node)
            .await
            .unwrap()
            .code;
        let node = Self {
            state,
            home,
            bin,
            daemon: None,
            task: task.id,
        };
        let h = node.home.0.clone();
        let out = node.axl(&[
            "node", "enroll", "--code", &code, "--name", "mini", "--server", &url,
        ]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("enrolled this machine as node mini"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(h.join(".axl/node-token"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        node
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_axl"));
        c.args(args)
            .env_clear()
            .env("HOME", &self.home.0)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("AXL_NODE_TICK_MS", "300")
            .env("AXL_RELEASES_URL", "off")
            .stdin(Stdio::null());
        c
    }

    fn axl(&self, args: &[&str]) -> std::process::Output {
        self.cmd(args).output().unwrap()
    }

    fn start(&mut self) {
        let log = std::fs::File::create(self.home.0.join("node.log")).unwrap();
        let child = self
            .cmd(&["node", "run"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.daemon = Some(child);
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.bin.join("mode"), mode).unwrap();
    }

    async fn queue(&self) -> FleetRunId {
        axle::http::fleet::service(&self.state)
            .request_run(self.task, Some("claude-code"), "human")
            .await
            .unwrap()
            .id
    }

    async fn wait_ended(&self, run: FleetRunId) -> FleetRun {
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let r = self.state.store.fleet_run(run).await.unwrap().unwrap();
            if !r.status.is_live() && r.status != RunStatus::Queued {
                return r;
            }
            assert!(
                Instant::now() < deadline,
                "run still {:?}; node log:\n{}",
                r.status,
                std::fs::read_to_string(self.home.0.join("node.log")).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn logs(&self, run: FleetRunId) -> String {
        self.state
            .store
            .fleet_run_logs(run, -1, 1000)
            .await
            .unwrap()
            .into_iter()
            .map(|l| format!("{}: {}\n", l.stream, l.text))
            .collect()
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.bin.join(name)).unwrap_or_default()
    }

    fn run_dir(&self, run: FleetRunId) -> PathBuf {
        self.home
            .0
            .join(".axl/runs")
            .join(run.as_uuid().to_string())
    }
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_gets_its_env_reports_its_summary_and_masks_the_token() {
    let mut node = Node::new().await;
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    assert_eq!(ended.exit_code, Some(0));
    assert_eq!(ended.summary.as_deref(), Some("did the work"));
    assert_eq!(ended.error, None);

    let env = node.file("claude.env");
    let token = env
        .lines()
        .find_map(|l| l.strip_prefix("AXL_TOKEN="))
        .unwrap()
        .to_string();
    assert!(token.len() > 20, "{env}");
    assert!(env.contains("AXL_HOST=mini.f1"), "{env}");
    assert!(
        env.contains(&format!("AXL_FLEET_RUN={}", run.as_uuid())),
        "{env}"
    );
    assert!(env.contains("STDIN=0"), "stdin is /dev/null: {env}");
    // The executor got the token on stdin: its argv names only the run.
    let parent = env.lines().find(|l| l.starts_with("PARENT=")).unwrap();
    assert!(parent.contains("node exec-run --run"), "{parent}");
    assert!(!parent.contains(&token), "{parent}");
    let argv = node.file("claude.argv");
    assert!(!argv.contains(&token), "{argv}");
    assert!(argv.contains("--strict-mcp-config"), "{argv}");

    let logs = node.logs(run).await;
    assert!(logs.contains("the token is <redacted>"), "{logs}");
    assert!(!logs.contains(&token), "{logs}");
    assert!(
        logs.contains("using this machine's GitHub credentials"),
        "{logs}"
    );
    // The clone stays for a while; its config holds no token; the scratch is wiped.
    let dir = node.run_dir(run);
    let git_config = std::fs::read_to_string(dir.join("clone/.git/config")).unwrap();
    assert!(!git_config.contains(&token), "{git_config}");
    assert!(!dir.join("tmp").exists() && !dir.join("cfg").exists());

    // Status and drain from the CLI.
    let out = node.axl(&["node", "status"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("node:        mini"), "{text}");
    assert!(text.contains("claude-code 2.1.351"), "{text}");
    let out = node.axl(&["node", "drain"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("is draining"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let nodes = node.state.store.fleet_nodes().await.unwrap();
    assert_eq!(nodes[0].status, axle::store::NodeStatus::Draining);

    // `axl uninstall`'s node part: no runs left, so it removes the Codex fleet profile
    // without waiting.
    let profile = node.home.0.join(".codex/axl-fleet.config.toml");
    std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
    std::fs::write(&profile, "# axl").unwrap();
    let mut out = Vec::new();
    axle::node::uninstall(&node.home.0, None, false, &mut out)
        .await
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("is draining"), "{text}");
    assert!(!profile.exists(), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signed_out_harness_fails_the_run_and_needs_sign_in() {
    let mut node = Node::new().await;
    node.mode("auth");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.exit_code, Some(1), "{ended:?}");
    assert!(
        ended
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("signed out"),
        "{ended:?}"
    );
    // The daemon stops offering it too (its next heartbeat says so).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let nodes = node.state.store.fleet_nodes().await.unwrap();
        let login = nodes[0]
            .harnesses
            .iter()
            .find(|h| h.name == "claude-code")
            .map(|h| h.login.clone());
        let state =
            std::fs::read_to_string(node.home.0.join(".axl/node-state.json")).unwrap_or_default();
        if login.as_deref() == Some("needs_login") && state.contains("needs_login") {
            break;
        }
        assert!(Instant::now() < deadline, "{nodes:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_kills_the_run_group_and_a_crashed_executor_is_reported() {
    let mut node = Node::new().await;
    node.mode("sleep");
    let run = node.queue().await;
    node.start();
    let pid_file = node.bin.join("claude.pid");
    wait_for("the harness to start", || pid_file.exists()).await;
    let pid: i32 = node.file("claude.pid").trim().parse().unwrap();
    assert!(alive(pid));
    axle::http::fleet::service(&node.state)
        .cancel_run(run, "human")
        .await
        .unwrap()
        .unwrap();
    wait_for("the harness to be killed", || !alive(pid)).await;

    // The executor dies under the harness: the daemon reports the crash.
    node.mode("crash");
    let _ = std::fs::remove_file(&pid_file);
    let run = node.queue().await;
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.exit_code, Some(-1), "{ended:?}");
    assert_eq!(
        ended.error.as_deref(),
        Some("executor crashed"),
        "{ended:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_harness_that_leaves_a_process_holding_its_output_still_finishes() {
    let mut node = Node::new().await;
    node.mode("background");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    assert_eq!(ended.exit_code, Some(0), "{ended:?}");
    assert_eq!(ended.summary.as_deref(), Some("left one behind"));
    let pid: i32 = node.file("bg.pid").trim().parse().unwrap();
    // The daemon stops what the executor left in the run's group.
    wait_for("the background process to be stopped", || !alive(pid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_daemon_refuses_to_start_and_leaves_the_runs_alone() {
    let mut node = Node::new().await;
    node.mode("sleep");
    let run = node.queue().await;
    node.start();
    let pid_file = node.bin.join("claude.pid");
    wait_for("the harness to start", || pid_file.exists()).await;
    let tmp = node.run_dir(run).join("tmp");
    assert!(tmp.exists());
    let out = node.axl(&["node", "run"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another axl node is already running"), "{err}");
    assert!(tmp.exists(), "the second daemon wiped a live run's scratch");
}
