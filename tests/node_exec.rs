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
  plugin)
    printf '%s\n' "$@" > "$d/plugin.argv"
    [ -f "$d/plugin-sleeps" ] && { touch "$d/plugin.started"; sleep "$(cat "$d/plugin-sleeps")"; }
    { echo "CACHE=$CLAUDE_CODE_PLUGIN_CACHE_DIR"; echo "HOME=$HOME"; echo "CONFIG=$CLAUDE_CONFIG_DIR"; } > "$d/plugin.env"
    sha="$(cat "$d/plugin-sha" 2>/dev/null)"
    [ -n "$sha" ] || sha="${5#*#}"
    mkdir -p "$CLAUDE_CODE_PLUGIN_CACHE_DIR/cache/p"
    printf '{"version":2,"plugins":{"%s@m":[{"scope":"user","installPath":"%s","gitCommitSha":"%s"}]}}' "$3" "$CLAUDE_CODE_PLUGIN_CACHE_DIR/cache/p" "$sha" > "$CLAUDE_CODE_PLUGIN_CACHE_DIR/installed_plugins.json"
    echo "{\"outcome\":\"ok\",\"pluginId\":\"$3@m\"}"
    exit 0 ;;
esac
prev=""
for a; do
  case "$prev" in
    --add-dir) [ -d "$a/.claude/skills" ] && (cd "$a/.claude/skills" && find . -type f | sort && cat ./*/SKILL.md) > "$d/skills.seen" ;;
    --append-system-prompt-file) cp "$a" "$d/instructions.seen" ;;
  esac
  prev="$a"
done
{
  echo "AXL_TOKEN=$AXL_TOKEN"
  echo "AXL_HOST=$AXL_HOST"
  echo "AXL_FLEET_RUN=$AXL_FLEET_RUN"
  echo "AXL_SERVER_URL=$AXL_SERVER_URL"
  echo "CLAUDE_CONFIG_DIR=$CLAUDE_CONFIG_DIR"
  echo "AXL_ACCOUNT=$AXL_ACCOUNT"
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
  trap)
    echo $$ > "$d/claude.pid"
    trap 'touch "$d/got-term"; exit 143' TERM
    sleep 60 &
    wait ;;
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

/// The fake `docker`: logs each call; `ps` prints the `docker.ps` file; `run` runs the
/// entrypoint on this machine with the arguments after the image (so the real `axl node
/// exec-run` and the fake harnesses run as if inside the container).
const DOCKER: &str = r#"#!/bin/sh
d="$(dirname "$0")"
printf '%s\n' "$*" >> "$d/docker.calls"
case "$1" in
  ps) cat "$d/docker.ps" 2>/dev/null; exit 0 ;;
  rm) exit 0 ;;
  run) shift ;;
  *) exit 1 ;;
esac
ep=""
while [ $# -gt 0 ]; do
  case "$1" in
    --entrypoint) ep="$2"; shift 2 ;;
    axl-fleet:test) shift; break ;;
    *) shift ;;
  esac
done
[ "$ep" = sh ] && env > "$d/docker.env"
exec "$ep" "$@"
"#;

/// The fake `kubectl`: logs each call; a probe pod runs its command here (the real `axl` and
/// the fake `claude` "in the image"); a run pod saves its stdin (the claim) next to the link,
/// then sleeps while a `kubectl.hold` file exists and exits with the `kubectl.exit` code.
const KUBECTL: &str = r#"#!/bin/sh
d="$(dirname "$0")"
printf '%s\n' "$*" >> "$d/kubectl.calls"
case "$*" in
  *" delete pod "*) exit 0 ;;
  *'"command":["axl","--version"]'*) exec axl --version ;;
  *'"command":["claude","--version"]'*) exec claude --version ;;
  *'"exec-run"'*)
    cat > "$d/kubectl.stdin"
    while [ -f "$d/kubectl.hold" ]; do sleep 0.1; done
    exit "$(cat "$d/kubectl.exit" 2>/dev/null || echo 0)" ;;
esac
exit 1
"#;

/// The fake `codex`: only its version.
const CODEX: &str = "#!/bin/sh\necho 'codex-cli 0.180.0'\n";

const CLAUDE_SECRET: &str = "sk-ant-oat01-test-secret-value";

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
        Self::build(false).await
    }

    /// [`Node::new`], with `AXL_SECRET_KEY` set (`sealed`): vault keys are usable.
    async fn build(sealed: bool) -> Self {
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
        // A GitHub that takes connections and never answers: a source read never finishes
        // (or leaves this machine) unless a test fills the skill cache itself.
        let github = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let github_url = format!("http://{}", github.local_addr().unwrap());
        std::mem::forget(github);
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_GITHUB_API_URL" => Some(github_url.clone()),
            // A k8s node offers its harnesses signed out: they run on a sealed vault key.
            "AXL_SECRET_KEY" if sealed => {
                Some("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".into())
            }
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

    /// Adds top-level keys and tables to `node.toml`.
    fn configure(&self, top: &str, tables: &str) {
        let path = self.home.0.join(".axl/node.toml");
        let old = std::fs::read_to_string(&path).unwrap();
        let text =
            format!("{top}\n{old}\n{tables}\n").replace("{bin}", &self.bin.display().to_string());
        std::fs::write(path, text).unwrap();
    }

    /// `executor = "docker"` with the fake `docker`, the real `axl` "in the image" and a Claude
    /// token file.
    fn docker(&self) {
        common::fake_bin::fake_bin(&self.bin, "docker", DOCKER);
        let _ = std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_axl"), self.bin.join("axl"));
        std::fs::write(self.bin.join("claude-token"), CLAUDE_SECRET).unwrap();
        self.configure(
            "executor = \"docker\"",
            "[docker]\nimage = \"axl-fleet:test\"\n[docker.login]\nclaude_token = \"{bin}/claude-token\"\ncodex_auth = \"{bin}/auth.json\"",
        );
    }

    /// `executor = "k8s"` with the fake `kubectl`, the real `axl` "in the image", and a vault
    /// key bound to Claude Code (a pod has no sign-in).
    async fn k8s(&self) {
        common::fake_bin::fake_bin(&self.bin, "kubectl", KUBECTL);
        let _ = std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_axl"), self.bin.join("axl"));
        self.configure(
            "executor = \"k8s\"",
            "[k8s]\nnamespace = \"axl-runs\"\nimage = \"axle-runner:test\"\ncontext = \"kind-test\"\nserver_url = \"https://axle.test\"",
        );
        common::bind_vault_key(&*self.state.store, None, time::OffsetDateTime::now_utc()).await;
    }

    fn kubectl_calls(&self) -> String {
        self.file("kubectl.calls")
    }

    /// `executor = "vm"`: a recipe whose scripts are fakes, `create_timeout_secs` as given.
    fn recipe(&self, create_timeout: u64) {
        self.configure(
            "executor = \"vm\"",
            &format!(
                r#"[recipe.vm]
create = "echo $$ > '{{bin}}/create.pid'; if [ -f '{{bin}}/create-fails' ]; then echo boom >&2; exit 3; fi; echo target-1; if [ -f '{{bin}}/create-sleeps' ]; then exec sleep 30; fi"
start = 'if [ -f "{{bin}}/unreported" ]; then exit 3; fi; exec "$AXL" node exec-run --run "$AXL_FLEET_RUN"'
destroy = "if kill -0 \"$(cat '{{bin}}/create.pid' 2>/dev/null)\" 2>/dev/null; then echo create-still-running >> '{{bin}}/destroyed'; fi; echo \"$AXL_FLEET_RUN $AXL_RECIPE_TARGET\" >> '{{bin}}/destroyed'"
create_timeout_secs = {create_timeout}"#
            ),
        );
    }

    fn recipe_destroy(&self, script: &str) {
        let path = self.home.0.join(".axl/node.toml");
        let old = std::fs::read_to_string(&path).unwrap();
        let quoted = toml::Value::String(script.to_string());
        let text = old
            .lines()
            .map(|line| {
                if line.starts_with("destroy = ") {
                    format!("destroy = {quoted}")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(path, text).unwrap();
    }

    fn calls(&self) -> String {
        self.file("docker.calls")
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
            tokio::time::sleep(Duration::from_millis(20)).await;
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

    /// A signed-in Claude account (`default`: the normal login) whose last reading has its
    /// weekly window at `used` percent.
    fn account(&self, name: &str, used: f64) {
        use time::format_description::well_known::Rfc3339;
        let accounts = self.home.0.join(".axl/accounts/claude");
        let dir = if name == "default" {
            self.home.0.clone()
        } else {
            accounts.join(name)
        };
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&accounts).unwrap();
        std::fs::write(
            dir.join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"x"}}"#,
        )
        .unwrap();
        let resets = (time::OffsetDateTime::now_utc() + time::Duration::days(1))
            .format(&Rfc3339)
            .unwrap();
        std::fs::write(
            accounts.join(format!(".{name}.limits.json")),
            format!(
                r#"{{"windows":[{{"minutes":10080,"used_percent":{used},"resets_at":"{resets}"}}]}}"#
            ),
        )
        .unwrap();
    }

    /// `~/.axl/accounts.toml`.
    fn account_settings(&self, text: &str) {
        std::fs::write(self.home.0.join(".axl/accounts.toml"), text).unwrap();
    }

    /// The `CLAUDE_CONFIG_DIR` and `AXL_ACCOUNT` the fake `claude` ran with.
    fn claude_account(&self) -> (String, String) {
        let env = self.file("claude.env");
        let var = |k: &str| {
            env.lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .unwrap_or_else(|| panic!("no {k}: {env}"))
                .to_string()
        };
        (var("CLAUDE_CONFIG_DIR"), var("AXL_ACCOUNT"))
    }

    fn account_dir(&self, name: &str) -> String {
        self.home
            .0
            .join(".axl/accounts/claude")
            .join(name)
            .display()
            .to_string()
    }

    fn run_dir(&self, run: FleetRunId) -> PathBuf {
        self.home
            .0
            .join(".axl/runs")
            .join(run.as_uuid().to_string())
    }
}

const MARKET_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// Owner instructions, one served skill and a workspace source set to `auto_install` with an
/// approved install of plugin `tool`: what a run's bundle carries.
async fn seed_bundle(node: &Node) {
    seed(node, true).await;
}

/// The served skill `review` of `acme/skills` at [`MARKET_SHA`].
fn review_skill() -> Vec<axle::service::sources::Skill> {
    vec![axle::service::sources::Skill {
        name: "review".into(),
        description: "Review the diff.".into(),
        body: "Read every hunk.".into(),
        always: false,
        path: "skills/review/SKILL.md".into(),
        files: [("refs/list.md".to_string(), "Tests pass.".to_string())].into(),
    }]
}

/// [`seed_bundle`], with the skill cache filled (`warm`) or left cold.
async fn seed(node: &Node, warm: bool) {
    let store = &node.state.store;
    let now = time::OffsetDateTime::now_utc();
    store
        .put_setting(
            axle::settings::SettingScope::User,
            "agent.instructions",
            Some(&serde_json::json!("Use conventional commits.")),
            "human",
            now,
        )
        .await
        .unwrap();
    let source = |repo: &str, mode: &str| axle::store::AgentSourceWrite {
        id: uuid::Uuid::now_v7(),
        repo: repo.into(),
        path: String::new(),
        reference: "main".into(),
        revision: MARKET_SHA.into(),
        policy: "review".into(),
        mode: mode.into(),
        applies_to: serde_json::json!("all"),
        audience: serde_json::json!([]),
        live_commit: None,
        seen_commit: None,
        origin: None,
        now,
    };
    store
        .put_source(&source("acme/skills", "serve"))
        .await
        .unwrap();
    if warm {
        node.state
            .skills
            .insert("acme/skills", "", MARKET_SHA, true, review_skill());
    }
    let market = store
        .put_source(&source("acme/market", "install"))
        .await
        .unwrap();
    assert!(
        store
            .set_source_auto_install(market.id, true)
            .await
            .unwrap()
    );
    let change = store
        .create_pending_change(&axle::store::PendingChangeWrite {
            id: uuid::Uuid::now_v7(),
            kind: "source_install".into(),
            subject: format!("acme/market @ {MARKET_SHA}"),
            from_value: None,
            to_value: Some(
                serde_json::json!({"plugins": ["tool"], "inventory": [], "external": []}),
            ),
            snapshot_id: None,
            created_at: now,
        })
        .await
        .unwrap();
    store
        .decide_pending_change(change.id, "approved", "owner", now)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_gets_its_instructions_skills_and_auto_installed_plugins() {
    let mut node = Node::new().await;
    seed_bundle(&node).await;
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    let dir = node.run_dir(run);

    // The skill as files under `axle/.claude/skills`, added with `--add-dir`.
    let argv = node.file("claude.argv");
    assert!(
        argv.contains(&format!("--add-dir\n{}\n", dir.join("axle").display())),
        "{argv}"
    );
    let seen = node.file("skills.seen");
    assert!(seen.contains("./review/SKILL.md"), "{seen}");
    assert!(seen.contains("./review/refs/list.md"), "{seen}");
    assert!(seen.contains("name: \"review\""), "{seen}");
    assert!(seen.contains("Read every hunk."), "{seen}");
    // The composed instructions, appended to the system prompt.
    let instructions = node.file("instructions.seen");
    assert!(
        instructions.contains("Use conventional commits."),
        "{instructions}"
    );
    assert!(instructions.contains("`review`"), "{instructions}");

    // The plugin, pinned, into the run's own plugin directory and a private config.
    let plugin = node.file("plugin.argv");
    assert_eq!(
        plugin,
        format!(
            "plugin\ninstall\ntool\n--marketplace\nacme/market#{MARKET_SHA}\n--scope\nuser\n--json\n"
        )
    );
    let env = node.file("plugin.env");
    let tmp = dir.join("tmp");
    assert!(
        env.contains(&format!("CACHE={}", tmp.join("plugins").display())),
        "{env}"
    );
    assert!(
        env.contains(&format!("HOME={}", tmp.join("plugin-home").display())),
        "{env}"
    );
    assert!(
        argv.contains(&format!(
            "--plugin-dir\n{}\n",
            tmp.join("plugins/cache/p").display()
        )),
        "{argv}"
    );
    // The run's own files are wiped with its scratch, just after the run reports its end.
    wait_for("the run's files to be wiped", || {
        !dir.join("axle").exists() && !tmp.exists()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bundle_waits_for_a_skill_source_still_being_read() {
    let mut node = Node::new().await;
    seed(&node, false).await;
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    // The source's read finishes a moment after the run asked for its bundle.
    let skills = node.state.skills.clone();
    let clone = node.run_dir(run).join("clone");
    tokio::spawn(async move {
        let cloned = Instant::now() + Duration::from_secs(20);
        while !clone.exists() && Instant::now() < cloned {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        skills.insert("acme/skills", "", MARKET_SHA, true, review_skill());
    });
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    let seen = node.file("skills.seen");
    assert!(seen.contains("./review/SKILL.md"), "{seen}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_auto_installed_plugin_at_another_commit_fails_the_run() {
    let mut node = Node::new().await;
    seed_bundle(&node).await;
    std::fs::write(node.bin.join("plugin-sha"), "f".repeat(40)).unwrap();
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Failed, "{ended:?}");
    let error = ended.error.unwrap_or_default();
    assert!(
        error.contains(&format!("is not the approved {MARKET_SHA}")),
        "{error}"
    );
    // The harness never started.
    assert!(node.file("claude.argv").is_empty());
}

/// The daemon's heartbeat renews a run's lease while its plugins install, before the harness
/// starts: each install may take minutes, longer than the lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lease_renews_while_plugins_install() {
    let mut node = Node::new().await;
    seed_bundle(&node).await;
    std::fs::write(node.bin.join("plugin-sleeps"), "3").unwrap();
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let started = node.bin.join("plugin.started");
    wait_for("the plugin install to start", || started.exists()).await;
    let lease = async || {
        let r = node.state.store.fleet_run(run).await.unwrap().unwrap();
        (r.lease_expires_at.unwrap(), r.status)
    };
    let (first, _) = lease().await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let (later, status) = lease().await;
    assert!(
        node.file("claude.argv").is_empty(),
        "the install ended before the check: lengthen plugin-sleeps"
    );
    assert!(status.is_live(), "{status:?}");
    assert!(
        later > first,
        "the lease did not renew during the install: {first} -> {later}"
    );
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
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
    // No named accounts: the harness's normal login.
    assert_eq!(node.claude_account(), (String::new(), String::new()));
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
    // The executor wipes the scratch just after it reports the run's end.
    wait_for("the scratch to be wiped", || {
        !dir.join("tmp").exists() && !dir.join("cfg").exists()
    })
    .await;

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
async fn node_run_uses_default_account() {
    let mut node = Node::new().await;
    node.account("work", 10.0);
    node.account_settings("[default]\nclaude = \"work\"\n");
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    assert_eq!(
        node.claude_account(),
        (node.account_dir("work"), "work".to_string())
    );
    let logs = node.logs(run).await;
    assert!(logs.contains("on claude-code account work"), "{logs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_run_auto_switches_off_a_limited_account() {
    let mut node = Node::new().await;
    node.account("default", 100.0);
    node.account("spare", 10.0);
    node.account_settings("auto_switch = true\n");
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    assert_eq!(
        node.claude_account(),
        (node.account_dir("spare"), "spare".to_string())
    );
    let logs = node.logs(run).await;
    assert!(
        logs.contains("is at its weekly limit") && logs.contains("starting on spare (auto-switch)"),
        "{logs}"
    );
}

/// `[harness.claude-code] account` beats the machine's default and is never switched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pinned_account_wins_over_the_default_and_is_never_switched() {
    let mut node = Node::new().await;
    node.account("work", 100.0);
    node.account("spare", 10.0);
    node.account_settings("auto_switch = true\n[default]\nclaude = \"spare\"\n");
    node.configure("", "[harness.claude-code]\naccount = \"work\"");
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    assert_eq!(
        node.claude_account(),
        (node.account_dir("work"), "work".to_string())
    );
    assert!(!node.logs(run).await.contains("auto-switch"));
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_kills_the_run_group_and_a_crashed_executor_is_reported() {
    let mut node = Node::new().await;
    node.mode("sleep");
    let run = node.queue().await;
    node.start();
    let pid_file = node.bin.join("claude.pid");
    wait_for("the harness to write its pid", || {
        pid_file.metadata().is_ok_and(|m| m.len() > 0)
    })
    .await;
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
    wait_for("the harness to write its pid", || {
        pid_file.metadata().is_ok_and(|m| m.len() > 0)
    })
    .await;
    let tmp = node.run_dir(run).join("tmp");
    assert!(tmp.exists());
    let out = node.axl(&["node", "run"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another axl node is already running"), "{err}");
    assert!(tmp.exists(), "the second daemon wiped a live run's scratch");
}

fn journal(node: &Node, run: FleetRunId) -> PathBuf {
    node.home
        .0
        .join(".axl/runs/.journal")
        .join(format!("{}.json", run.as_uuid()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_docker_run_gets_the_claim_on_stdin_in_a_locked_down_container() {
    let mut node = Node::new().await;
    node.docker();
    node.mode("ok");
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    assert_eq!(ended.summary.as_deref(), Some("did the work"));

    let token = node
        .file("claude.env")
        .lines()
        .find_map(|l| l.strip_prefix("AXL_TOKEN=").map(str::to_string))
        .unwrap();
    assert!(token.len() > 20);
    let name = format!("axl-run-{}", run.as_uuid());
    let calls = node.calls();
    let run_call = calls
        .split("\nrun ")
        .find(|c| c.contains("--entrypoint sh"))
        .unwrap_or_else(|| panic!("no docker run: {calls}"));
    for want in [
        format!(
            "--rm -i --init --name {name} --label axl.run={}",
            run.as_uuid()
        ),
        "--label axl.node=mini".into(),
        "--cap-drop ALL --security-opt no-new-privileges".into(),
        "--user ".into(),
        format!(
            "{}/claude-token:/mnt/login/claude-oauth-token:ro",
            node.bin.display()
        ),
    ] {
        assert!(run_call.contains(&want), "{want}: {run_call}");
    }
    // No Codex login file: not mounted.
    assert!(!run_call.contains("auth.json:ro"), "{run_call}");
    assert!(!run_call.contains("--privileged") && !run_call.contains("docker.sock"));
    // Neither the run token nor the Claude token is in docker's argv or env.
    let env = node.file("docker.env");
    for secret in [token.as_str(), CLAUDE_SECRET] {
        assert!(!calls.contains(secret), "argv: {calls}");
        assert!(!env.contains(secret), "env: {env}");
    }
    // The container is the sandbox: the harness runs `full` though the node is sandboxed.
    let argv = node.file("claude.argv");
    assert!(argv.contains("--dangerously-skip-permissions"), "{argv}");
    wait_for("docker rm -f", || {
        node.calls().contains(&format!("rm -f {name}"))
    })
    .await;
    let nodes = node.state.store.fleet_nodes().await.unwrap();
    assert!(
        nodes[0].labels.contains(&"executor:docker".to_string()),
        "{nodes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_docker_run_sends_sigterm_then_removes_the_container() {
    let mut node = Node::new().await;
    node.docker();
    node.mode("trap");
    let run = node.queue().await;
    node.start();
    let pid_file = node.bin.join("claude.pid");
    wait_for("the harness to write its pid", || {
        pid_file.metadata().is_ok_and(|m| m.len() > 0)
    })
    .await;
    let pid: i32 = node.file("claude.pid").trim().parse().unwrap();
    axle::http::fleet::service(&node.state)
        .cancel_run(run, "human")
        .await
        .unwrap()
        .unwrap();
    wait_for("the harness to get SIGTERM", || {
        node.bin.join("got-term").exists()
    })
    .await;
    wait_for("the harness to stop", || !alive(pid)).await;
    let name = format!("axl-run-{}", run.as_uuid());
    wait_for("docker rm -f", || {
        node.calls().contains(&format!("rm -f {name}"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_docker_run_past_the_run_limit_is_stopped_and_failed() {
    let mut node = Node::new().await;
    node.docker();
    node.mode("sleep");
    let run = node.queue().await;
    let log = std::fs::File::create(node.home.0.join("node.log")).unwrap();
    node.daemon = Some(
        node.cmd(&["node", "run"])
            .env("AXL_NODE_RUN_LIMIT_MS", "1500")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.exit_code, Some(-1), "{ended:?}");
    assert!(
        ended
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("run limit"),
        "{ended:?}"
    );
    let pid: i32 = node.file("claude.pid").trim().parse().unwrap();
    wait_for("the harness to stop", || !alive(pid)).await;
    let name = format!("axl-run-{}", run.as_uuid());
    wait_for("docker rm -f", || {
        node.calls().contains(&format!("rm -f {name}"))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_docker_node_sweeps_leftover_containers_and_offers_codex_while_sandboxed() {
    let mut node = Node::new().await;
    node.docker();
    common::fake_bin::fake_bin(&node.bin, "codex", CODEX);
    std::fs::write(node.bin.join("auth.json"), "{}").unwrap();
    std::fs::write(node.bin.join("docker.ps"), "axl-run-leftover\n").unwrap();
    node.start();
    wait_for("the leftover to be removed", || {
        node.calls().contains("rm -f axl-run-leftover")
    })
    .await;
    assert!(
        node.calls()
            .contains("ps -a --filter label=axl.run --filter label=axl.node=mini"),
        "{}",
        node.calls()
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let nodes = node.state.store.fleet_nodes().await.unwrap();
        let codex = nodes
            .first()
            .and_then(|n| n.harnesses.iter().find(|h| h.name == "codex"));
        if let Some(codex) = codex {
            assert_eq!(codex.login, "ok");
            assert_eq!(nodes[0].permission_profile, "sandboxed");
            assert!(nodes[0].labels.contains(&"executor:docker".to_string()));
            break;
        }
        assert!(Instant::now() < deadline, "{nodes:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn destroy_runs_after_a_finish_a_cancel_and_a_failed_create() {
    let mut node = Node::new().await;
    node.recipe(600);
    node.mode("ok");
    let done = node.queue().await;
    node.start();
    let ended = node.wait_ended(done).await;
    assert_eq!(ended.status, RunStatus::Finished, "{ended:?}");
    let destroyed = |run: FleetRunId| format!("{} target-1", run.as_uuid());
    wait_for("destroy after a finish", || {
        node.file("destroyed").contains(&destroyed(done))
    })
    .await;

    node.mode("sleep");
    let pid_file = node.bin.join("claude.pid");
    let cancelled = node.queue().await;
    wait_for("the harness to write its pid", || {
        pid_file.metadata().is_ok_and(|m| m.len() > 0)
    })
    .await;
    let pid: i32 = node.file("claude.pid").trim().parse().unwrap();
    axle::http::fleet::service(&node.state)
        .cancel_run(cancelled, "human")
        .await
        .unwrap()
        .unwrap();
    wait_for("the harness to stop", || !alive(pid)).await;
    wait_for("destroy after a cancel", || {
        node.file("destroyed").contains(&destroyed(cancelled))
    })
    .await;

    std::fs::write(node.bin.join("create-fails"), "").unwrap();
    let failed = node.queue().await;
    let ended = node.wait_ended(failed).await;
    assert_eq!(ended.exit_code, Some(-1), "{ended:?}");
    assert_eq!(
        ended.error.as_deref(),
        Some("recipe vm: create exited with 3"),
        "{ended:?}"
    );
    wait_for("destroy after a failed create", || {
        node.file("destroyed")
            .contains(&format!("{} ", failed.as_uuid()))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let all = node.file("destroyed");
    for run in [done, cancelled, failed] {
        let n = all.matches(&run.as_uuid().to_string()).count();
        assert_eq!(n, 1, "destroy ran {n} times for {run:?}: {all}");
        assert!(!journal(&node, run).exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_script_past_its_timeout_is_killed_and_destroy_still_runs() {
    let mut node = Node::new().await;
    node.recipe(1);
    std::fs::write(node.bin.join("create-sleeps"), "").unwrap();
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(
        ended.error.as_deref(),
        Some("recipe vm: create timed out after 1 s"),
        "{ended:?}"
    );
    let pid: i32 = node.file("create.pid").trim().parse().unwrap();
    wait_for("the create group to be killed", || !alive(pid)).await;
    // `create` printed its target before it hung: `destroy` gets it.
    wait_for("destroy with the target", || {
        node.file("destroyed")
            .contains(&format!("{} target-1", run.as_uuid()))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daemon_restart_mid_create_kills_the_script_group() {
    let mut node = Node::new().await;
    node.recipe(600);
    std::fs::write(node.bin.join("create-sleeps"), "").unwrap();
    let run = node.queue().await;
    node.start();
    wait_for("create to print its target", || {
        std::fs::read_to_string(journal(&node, run))
            .is_ok_and(|j| j.contains("target-1") && j.contains("script_started"))
    })
    .await;
    let pid: i32 = node.file("create.pid").trim().parse().unwrap();
    let mut daemon = node.daemon.take().unwrap();
    daemon.kill().unwrap();
    let _ = daemon.wait();
    assert!(alive(pid));
    node.start();
    wait_for("the create group to be stopped", || !alive(pid)).await;
    wait_for("destroy with the target", || {
        node.file("destroyed")
            .contains(&format!("{} target-1", run.as_uuid()))
    })
    .await;
    wait_for("the journal entry to go", || !journal(&node, run).exists()).await;
    // `create` exec'd `sleep` (no `axl-recipe` in its argv any more): it was still stopped,
    // and before `destroy` ran.
    assert!(
        !node.file("destroyed").contains("create-still-running"),
        "{}",
        node.file("destroyed")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreported_finish_leaves_no_marker_and_the_daemon_reports_it() {
    let mut node = Node::new().await;
    node.recipe(600);
    // `start` exits as `exec-run` does when it could not report the run.
    std::fs::write(node.bin.join("unreported"), "").unwrap();
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.exit_code, Some(-1), "{ended:?}");
    assert_eq!(
        ended.error.as_deref(),
        Some("executor crashed"),
        "{ended:?}"
    );
    assert!(!node.run_dir(run).join("finished").exists());
    wait_for("destroy", || {
        node.file("destroyed")
            .contains(&format!("{} target-1", run.as_uuid()))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_daemon_destroys_what_the_last_one_left() {
    let mut node = Node::new().await;
    node.recipe(600);
    node.mode("sleep");
    let run = node.queue().await;
    node.start();
    let pid_file = node.bin.join("claude.pid");
    wait_for("the harness to write its pid", || {
        pid_file.metadata().is_ok_and(|m| m.len() > 0)
    })
    .await;
    let pid: i32 = node.file("claude.pid").trim().parse().unwrap();
    assert!(journal(&node, run).exists());
    // SIGKILL: the daemon cleans nothing up; its run's group lives on.
    let mut daemon = node.daemon.take().unwrap();
    daemon.kill().unwrap();
    let _ = daemon.wait();
    assert!(alive(pid));
    assert!(!node.file("destroyed").contains(&run.as_uuid().to_string()));
    node.start();
    wait_for("the orphan group to be stopped", || !alive(pid)).await;
    wait_for("destroy with the journaled target", || {
        node.file("destroyed")
            .contains(&format!("{} target-1", run.as_uuid()))
    })
    .await;
    wait_for("the journal entry to go", || !journal(&node, run).exists()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recipe_declarations_offer_remote_harness_and_report_capabilities() {
    let mut node = Node::new().await;
    node.configure(
        "executor = \"vm\"",
        r#"[harness.claude-code]
enabled = false
[recipe.vm]
start = 'exec "$AXL" node exec-run --run "$AXL_FLEET_RUN"'
idle_stop = true
persist_on_stop = true
memory_pause = false
suspend = "vm pause $AXL_RECIPE_TARGET"
resume = "vm resume $AXL_RECIPE_TARGET"
[[recipe.vm.harnesses]]
name = "codex"
version = "codex-cli 0.179.0"
login = "ok"
[[recipe.vm.harnesses]]
name = "claude-code"
version = "2.1.351"
login = "ok""#,
    );
    let mut config = axle::node::config::NodeConfig::load(&node.home.0).unwrap();
    config.permission_profile = "full".into();
    config.save(&node.home.0).unwrap();
    node.start();
    wait_for("remote recipe offer", || {
        axle::node::config::NodeState::load(&node.home.0).is_some_and(|state| {
            state.heartbeat.harnesses.len() == 1 && state.heartbeat.harnesses[0].name == "codex"
        })
    })
    .await;
    let out = node.axl(&["node", "status"]);
    let status = String::from_utf8_lossy(&out.stdout);
    assert!(
        status.contains(
            "recipe capabilities: idle_stop=yes, persist_on_stop=yes, memory_pause=no, suspend/resume=available"
        ),
        "{status}"
    );
    assert!(status.contains("codex-cli 0.179.0"), "{status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_recipe_destroy_retries_after_restart_on_persisted_backoff() {
    let mut node = Node::new().await;
    node.recipe(600);
    node.recipe_destroy(&format!(
        "n=$(cat '{}/destroy-count' 2>/dev/null || echo 0); n=$((n + 1)); echo $n > '{}/destroy-count'; if [ $n -eq 1 ]; then echo wrong-target; exit 1; fi; if ! mkdir '{}/destroy-lock' 2>/dev/null; then echo overlap >> '{}/destroy-overlap'; exit 3; fi; sleep 1; rmdir '{}/destroy-lock'; echo \"$AXL_FLEET_RUN $AXL_RECIPE_TARGET\" >> '{}/destroyed'",
        node.bin.display(), node.bin.display(), node.bin.display(), node.bin.display(), node.bin.display(), node.bin.display()
    ));
    let run = node.queue().await;
    node.start();
    wait_for("first failed destroy journal", || {
        serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(journal(&node, run)).unwrap_or_default(),
        )
        .ok()
        .is_some_and(|entry| {
            entry["destroy_attempts"] == 1 && entry["destroy_next_retry_at"].as_u64().is_some()
        })
    })
    .await;
    let entry: serde_json::Value =
        serde_json::from_slice(&std::fs::read(journal(&node, run)).unwrap()).unwrap();
    assert_eq!(entry["destroy_attempts"], 1);
    assert_eq!(entry["target"], "target-1");
    let retry_at = entry["destroy_next_retry_at"].as_u64().unwrap();
    let status = String::from_utf8_lossy(&node.axl(&["node", "status"]).stdout).to_string();
    assert!(
        status.contains(&format!(
            "destroy retry: run {} (attempt 1, next in ",
            run.as_uuid()
        )),
        "{status}"
    );

    let mut daemon = node.daemon.take().unwrap();
    daemon.kill().unwrap();
    let _ = daemon.wait();
    node.start();
    while std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        < retry_at
    {
        assert_eq!(node.file("destroy-count").trim(), "1");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_for("successful retry", || {
        node.file("destroy-count").trim() == "2"
    })
    .await;
    assert!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            >= retry_at,
        "destroy retry ran before its persisted deadline"
    );
    wait_for("journal removed after retry", || {
        !journal(&node, run).exists()
    })
    .await;
    assert_eq!(
        node.file("destroyed").trim(),
        format!("{} target-1", run.as_uuid())
    );
    assert!(
        !node.bin.join("destroy-overlap").exists(),
        "destroy attempts overlapped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_k8s_run_gets_the_claim_on_stdin_and_reports_kubectls_exit_code() {
    let mut node = Node::build(true).await;
    node.k8s().await;
    std::fs::write(node.bin.join("kubectl.exit"), "42").unwrap();
    let run = node.queue().await;
    node.start();
    let ended = node.wait_ended(run).await;
    assert_eq!(ended.exit_code, Some(42), "{ended:?}");
    assert!(
        ended
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("kubectl exited with 42"),
        "{ended:?}"
    );

    // The claim, with the run's token, arrived on stdin; the pod runs `full`.
    let stdin: serde_json::Value = serde_json::from_str(&node.file("kubectl.stdin")).unwrap();
    assert_eq!(stdin["run"], run.as_uuid().to_string());
    let token = stdin["token"].as_str().unwrap().to_string();
    assert!(token.len() > 20, "{stdin}");
    assert_eq!(stdin["node"]["permission_profile"], "full");
    assert_eq!(stdin["node"]["work_root"], "/work");
    assert_eq!(stdin["node"]["server_url"], "https://axle.test");

    let name = format!("axl-run-{}", run.as_uuid());
    let calls = node.kubectl_calls();
    let run_call = calls
        .lines()
        .find(|c| c.contains("exec-run"))
        .unwrap_or_else(|| panic!("no kubectl run: {calls}"));
    assert!(
        run_call.starts_with(&format!(
            "--context kind-test -n axl-runs run {name} --image=axle-runner:test --restart=Never --rm -i --quiet"
        )),
        "{run_call}"
    );
    assert!(
        run_call.contains(&format!("--labels=axl.run={},axl.node=mini", run.as_uuid())),
        "{run_call}"
    );
    assert!(
        !calls.contains(&token),
        "no token in kubectl's argv: {calls}"
    );
    // At start-up the sweep; after the run its pod is deleted (a no-op after `--rm`).
    assert!(
        calls.lines().next().unwrap_or_default()
            == "--context kind-test -n axl-runs delete pod -l axl.node=mini --wait=false --ignore-not-found --request-timeout=30s",
        "{calls}"
    );
    wait_for("kubectl delete pod", || {
        node.kubectl_calls()
            .contains(&format!("delete pod {name} --wait=false"))
    })
    .await;
    let nodes = node.state.store.fleet_nodes().await.unwrap();
    assert!(
        nodes[0].labels.contains(&"executor:k8s".to_string()),
        "{nodes:?}"
    );
    let claude = nodes[0]
        .harnesses
        .iter()
        .find(|h| h.name == "claude-code")
        .unwrap();
    assert_eq!(claude.login, "needs_login", "a pod has no sign-in");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_k8s_run_deletes_its_pod() {
    let mut node = Node::build(true).await;
    node.k8s().await;
    std::fs::write(node.bin.join("kubectl.hold"), "").unwrap();
    let run = node.queue().await;
    node.start();
    wait_for("the pod to get its claim", || {
        node.bin.join("kubectl.stdin").exists()
    })
    .await;
    axle::http::fleet::service(&node.state)
        .cancel_run(run, "human")
        .await
        .unwrap()
        .unwrap();
    let name = format!("axl-run-{}", run.as_uuid());
    wait_for("kubectl delete pod on stop", || {
        node.kubectl_calls()
            .contains(&format!("delete pod {name} --wait=false"))
    })
    .await;
}
