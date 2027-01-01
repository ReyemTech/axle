//! The fleet node daemon (`axl node`, plan `2026-12-21-fleets-2-run-queue-and-node.md` §7):
//! enroll this machine, then take queued runs from the server and run each in a child
//! `axl node exec-run` in its own session. Client code: it never imports a server module.

pub mod api;
pub mod config;
pub mod docker;
pub mod exec;
pub mod git_credential;
pub mod harness;
pub mod k8s;
pub mod recipe;

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use uuid::Uuid;

use api::{ApiError, NodeApi};
use config::{NodeConfig, NodeState};
use harness::RunDirs;

use crate::shared::fleet::{self as wire, ActiveRun, ClaimedRun, HarnessOffer, StreamHint};

/// Heartbeat and claim poll (plan §7.4); `AXL_NODE_TICK_MS` shortens it for tests.
const TICK: Duration = Duration::from_secs(30);
/// A cancelled run's group gets `SIGKILL` this long after `SIGTERM`.
const KILL_GRACE: Duration = Duration::from_secs(10);
/// How often the harnesses (and their logins) are probed again.
const REPROBE: Duration = Duration::from_secs(5 * 60);
/// Reconnect delay for the hint stream.
const STREAM_RETRY: Duration = Duration::from_secs(5);

fn tick() -> Duration {
    std::env::var("AXL_NODE_TICK_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(TICK, Duration::from_millis)
}

/// How often the harnesses are probed again: a k8s probe starts pods, so far less often.
fn reprobe(cfg: &NodeConfig) -> Duration {
    if cfg.executor() == config::K8S {
        k8s::REPROBE
    } else {
        REPROBE
    }
}

/// How long a run may go before the node stops it: 8 h in a container (or `[k8s]
/// active_deadline_secs`), a recipe's
/// `max_session_minutes`, none for a local run. `AXL_NODE_RUN_LIMIT_MS` overrides it (tests).
fn run_limit(cfg: &NodeConfig) -> Option<Duration> {
    if let Some(ms) = std::env::var("AXL_NODE_RUN_LIMIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Some(Duration::from_millis(ms));
    }
    match cfg.executor() {
        config::DOCKER => Some(docker::MAX_RUN),
        config::K8S => cfg.k8s.as_ref().map(k8s::run_limit),
        _ => cfg
            .recipe()
            .and_then(|(_, r)| r.max_session_minutes)
            .map(|m| Duration::from_secs(m * 60)),
    }
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Sends `sig` to the process group `pgid` (each run's executor leads its own session).
fn kill_group(pgid: u32, sig: i32) {
    if pgid > 1 {
        // SAFETY: kill has no memory preconditions; a negative pid names the group.
        unsafe { libc::kill(-(pgid as i32), sig) };
    }
}

fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 1 && unsafe { libc::kill(pid as i32, 0) } == 0
}

/// A run the daemon started.
struct Child {
    claim: ClaimedRun,
    proc: tokio::process::Child,
    pid: u32,
    /// When it was told to stop (`SIGTERM`); `SIGKILL` follows after `KILL_GRACE`.
    stopping: Option<Instant>,
    started: Instant,
    /// Stopped by the node's run limit: the node reports how it ended.
    limit_hit: bool,
}

struct Daemon {
    home: PathBuf,
    cfg: NodeConfig,
    token: String,
    api: NodeApi,
    exe: PathBuf,
    work_root: PathBuf,
    children: HashMap<Uuid, Child>,
    /// Cleanup processes currently retrying a recipe's journaled destroy.
    cleanup_tasks: HashMap<Uuid, tokio::task::JoinHandle<Option<u64>>>,
    /// Keeps failed retries throttled even when the journal could not be written.
    cleanup_retry_at: HashMap<Uuid, Instant>,
    offers: Vec<HarnessOffer>,
    /// Harnesses a run found signed out: not offered until a probe passes again.
    needs_login: HashMap<String, Instant>,
    probed_at: Instant,
    /// Process groups whose executor exited, each with when it was sent `SIGTERM`: what is
    /// left of them gets `SIGKILL` once `KILL_GRACE` passed.
    stragglers: Vec<(u32, Instant)>,
    drain: bool,
    keep_workdir_hours: u32,
    /// The last heartbeat error, so a failing server is reported once, not every tick.
    last_error: Option<String>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Daemon {
    async fn retry_recipe_cleanup(&mut self) {
        let finished: Vec<Uuid> = self
            .cleanup_tasks
            .iter()
            .filter_map(|(run, task)| task.is_finished().then_some(*run))
            .collect();
        for run in finished {
            if let Some(task) = self.cleanup_tasks.remove(&run) {
                match task.await {
                    Ok(Some(at)) => {
                        let seconds = at.saturating_sub(unix_now());
                        if seconds > 0 {
                            self.cleanup_retry_at
                                .insert(run, Instant::now() + Duration::from_secs(seconds));
                        }
                    }
                    Ok(None) | Err(_) => {
                        self.cleanup_retry_at.remove(&run);
                    }
                }
            }
        }
        for entry in recipe::due(&self.cfg, &self.work_root) {
            if self.children.contains_key(&entry.run)
                || self.cleanup_tasks.contains_key(&entry.run)
                || self
                    .cleanup_retry_at
                    .get(&entry.run)
                    .is_some_and(|at| *at > Instant::now())
            {
                continue;
            }
            let run = entry.run;
            self.cleanup_retry_at.remove(&run);
            let cfg = self.cfg.clone();
            let work_root = self.work_root.clone();
            self.cleanup_tasks.insert(
                run,
                tokio::spawn(recipe::destroy_orphan(cfg, work_root, entry)),
            );
        }
    }

    fn free(&self) -> u32 {
        self.cfg.capacity.saturating_sub(self.children.len() as u32)
    }

    /// The offers as the server should see them.
    fn harnesses(&self) -> Vec<HarnessOffer> {
        self.offers
            .iter()
            .map(|o| {
                let mut o = o.clone();
                if self.needs_login.contains_key(&o.name) {
                    o.login = "needs_login".into();
                }
                // The account a local run picks can change between probes (settings,
                // auto-switch), so every heartbeat and claim reads it again.
                o.account_ref = harness::selected_account_ref(&self.home, &self.cfg, &o.name);
                o
            })
            .collect()
    }

    async fn probe(&mut self) {
        let mut offers = Vec::new();
        let declared_recipe = self
            .cfg
            .recipe()
            .is_some_and(|(_, recipe)| recipe.harnesses.is_some());
        if let (config::DOCKER, Some(d)) = (self.cfg.executor(), &self.cfg.docker) {
            offers = docker::probe(&self.cfg, d, &self.home).await;
        } else if let (config::K8S, Some(k)) = (self.cfg.executor(), &self.cfg.k8s) {
            offers = k8s::probe(&self.cfg, k).await;
        } else if let Some((_, recipe)) = self.cfg.recipe()
            && let Some(declared) = &recipe.harnesses
        {
            offers = harness::recipe_offers(&self.cfg, declared);
        } else {
            for h in wire::HARNESSES {
                if let Some(o) = harness::probe(&self.home, &self.cfg, h).await {
                    offers.push(o);
                }
            }
        }
        for o in &offers {
            if o.signed_in() && !declared_recipe {
                self.needs_login.remove(&o.name);
            }
        }
        if offers != self.offers {
            let names: Vec<String> = offers
                .iter()
                .map(|o| format!("{} {} ({})", o.name, o.version, o.login))
                .collect();
            eprintln!(
                "axl node: offering {}",
                if names.is_empty() {
                    "no harness".to_string()
                } else {
                    names.join(", ")
                }
            );
        }
        self.offers = offers;
        self.probed_at = Instant::now();
        if !matches!(self.cfg.executor(), config::DOCKER | config::K8S)
            && self.offers.iter().any(|o| o.name == "codex")
        {
            self.write_codex_profile();
        }
    }

    /// `$CODEX_HOME/axl-fleet.config.toml`, rewritten only when it differs.
    fn write_codex_profile(&self) {
        let dir = harness::codex_home(&self.home, &|k| std::env::var(k).ok());
        let path = harness::codex_profile_path(&dir);
        let text = harness::codex_profile(&self.exe);
        if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            return;
        }
        let written = std::fs::create_dir_all(&dir)
            .and_then(|()| crate::install::fsutil::write_atomic(&path, text.as_bytes(), 0o600));
        if let Err(e) = written {
            eprintln!("axl node: cannot write {}: {e}", path.display());
        }
    }

    fn heartbeat_body(&self) -> wire::Heartbeat {
        wire::Heartbeat {
            harnesses: self.harnesses(),
            capacity: self.cfg.capacity,
            free: self.free(),
            labels: self.cfg.reported_labels(),
            active: self
                .children
                .values()
                .map(|c| ActiveRun {
                    run: c.claim.run,
                    epoch: c.claim.epoch,
                    phase: "running".into(),
                })
                .collect(),
            version: crate::version::VERSION.to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            permission_profile: self.cfg.permission_profile.clone(),
            drain: None,
        }
    }

    async fn heartbeat(&mut self) {
        let body = self.heartbeat_body();
        match self.api.heartbeat(&self.token, &body).await {
            Ok(reply) => {
                if self.last_error.take().is_some() {
                    eprintln!("axl node: connected to {}", self.cfg.server_url);
                }
                if reply.drain != self.drain {
                    eprintln!(
                        "axl node: {}",
                        if reply.drain {
                            "draining: no new runs"
                        } else {
                            "taking runs again"
                        }
                    );
                }
                self.drain = reply.drain;
                self.keep_workdir_hours = reply.keep_workdir_hours;
                for run in reply.cancel {
                    self.stop(run, "the server cancelled it");
                }
            }
            Err(e) => {
                let e = e.to_string();
                if self.last_error.as_deref() != Some(e.as_str()) {
                    eprintln!("axl node: heartbeat failed: {e}");
                }
                self.last_error = Some(e);
            }
        }
        let state = NodeState {
            pid: std::process::id(),
            updated_at: now_rfc3339(),
            heartbeat: body,
            drain: self.drain,
        };
        let _ = state.save(&self.home);
    }

    async fn claim(&mut self) {
        while !self.drain && self.free() > 0 {
            // Signed-out harnesses are offered too: the server admits one only with a vault
            // API key bound to it, as only the server knows the bindings.
            let harnesses: Vec<HarnessOffer> = self.harnesses();
            if harnesses.is_empty() {
                return;
            }
            let req = wire::ClaimRequest {
                free: self.free(),
                harnesses,
            };
            match self.api.claim(&self.token, &req).await {
                Ok(Some(claim)) => self.start(claim).await,
                Ok(None) => return,
                Err(e) => {
                    eprintln!("axl node: claim failed: {e}");
                    return;
                }
            }
        }
    }

    /// Starts `claim` in its own session, its claim on stdin: `axl node exec-run` (local), a
    /// `docker run` of it, or `axl node exec-recipe`.
    async fn start(&mut self, claim: ClaimedRun) {
        let run = claim.run;
        let run_arg = run.to_string();
        let mut input = exec::ExecInput { claim, node: None };
        let mut cmd = match (self.cfg.executor(), &self.cfg.docker, &self.cfg.k8s) {
            (config::LOCAL, ..) => {
                let mut c = tokio::process::Command::new(&self.exe);
                c.args(["node", "exec-run", "--run", &run_arg]);
                c
            }
            (config::DOCKER, Some(d), _) => {
                // Made here, as this user: Docker would create a missing bind source as root.
                let _ = exec::make_private_dir(&RunDirs::new(&self.work_root, run).root);
                // SAFETY: getuid and getgid cannot fail.
                let ids = unsafe { (libc::getuid(), libc::getgid()) };
                let args = docker::run_args(&self.cfg, d, &self.home, &self.work_root, run, ids);
                input.node = Some(docker::inner_config(&self.cfg, d, &self.work_root));
                let mut c = tokio::process::Command::new("docker");
                c.args(args);
                c
            }
            (config::K8S, _, Some(k)) => {
                input.node = Some(k8s::inner_config(&self.cfg, k));
                let mut c = tokio::process::Command::new("kubectl");
                c.args(k8s::run_args(&self.cfg, k, run));
                c
            }
            _ => {
                // The environment has no `node.toml`: `start` passes these settings on.
                let mut inner = NodeConfig::new(&self.cfg.server_url, &self.cfg.name);
                inner.capacity = self.cfg.capacity;
                inner.permission_profile = self.cfg.permission_profile.clone();
                inner.allow = self.cfg.allow.clone();
                input.node = Some(inner);
                let mut c = tokio::process::Command::new(&self.exe);
                c.args(["node", "exec-recipe", "--run", &run_arg]);
                c
            }
        };
        let claim = input.claim.clone();
        cmd.stdin(std::process::Stdio::piped())
            .env_remove(crate::session_mode::SESSION_ENV)
            .kill_on_drop(false);
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut proc = match cmd.spawn() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("axl node: cannot start run {run}: {e}");
                let report = wire::FinishReport {
                    exit_code: -1,
                    error: Some(format!("the node could not start its executor: {e}")),
                    ..wire::FinishReport::default()
                };
                let _ = self
                    .api
                    .finish(run, &claim.token, claim.epoch, &report)
                    .await;
                return;
            }
        };
        let pid = proc.id().unwrap_or(0);
        if let Some(mut stdin) = proc.stdin.take() {
            let json = serde_json::to_vec(&input).unwrap_or_default();
            let _ = stdin.write_all(&json).await;
        }
        eprintln!(
            "axl node: run {run} (task {}, {}) started as pid {pid}",
            claim.short, claim.harness
        );
        self.children.insert(
            run,
            Child {
                claim,
                proc,
                pid,
                stopping: None,
                started: Instant::now(),
                limit_hit: false,
            },
        );
    }

    fn stop(&mut self, run: Uuid, why: &str) {
        if let Some(c) = self.children.get_mut(&run)
            && c.stopping.is_none()
        {
            eprintln!("axl node: stopping run {run}: {why}");
            kill_group(c.pid, libc::SIGTERM);
            c.stopping = Some(Instant::now());
            // A signal to kubectl leaves the pod running: delete it (its grace does the rest).
            if let Some(k) = self
                .cfg
                .k8s
                .as_ref()
                .filter(|_| self.cfg.executor() == config::K8S)
            {
                tokio::spawn(k8s::remove(k.clone(), run));
            }
        }
    }

    /// Children that exited: report a crash for an executor that never finished; note a
    /// signed-out harness. `SIGKILL` for groups that ignored `SIGTERM`.
    async fn reap(&mut self) -> bool {
        self.stragglers.retain(|(pgid, at)| {
            let due = at.elapsed() >= KILL_GRACE;
            if due {
                kill_group(*pgid, libc::SIGKILL);
            }
            !due
        });
        let docker = self.cfg.executor() == config::DOCKER;
        let pods = self
            .cfg
            .k8s
            .clone()
            .filter(|_| self.cfg.executor() == config::K8S);
        if let Some(limit) = run_limit(&self.cfg) {
            let over: Vec<Uuid> = self
                .children
                .iter()
                .filter(|(_, c)| c.stopping.is_none() && c.started.elapsed() >= limit)
                .map(|(r, _)| *r)
                .collect();
            for run in over {
                self.stop(run, "it reached this node's run limit");
                if let Some(c) = self.children.get_mut(&run) {
                    c.limit_hit = true;
                }
            }
        }
        let mut ended = Vec::new();
        for (run, c) in self.children.iter_mut() {
            if let Some(at) = c.stopping
                && at.elapsed() >= KILL_GRACE
            {
                kill_group(c.pid, libc::SIGKILL);
                if docker {
                    // Killing the `docker run` client does not stop its container.
                    tokio::spawn(docker::remove(*run));
                }
            }
            if let Ok(Some(status)) = c.proc.try_wait() {
                ended.push((*run, status));
            }
        }
        let any = !ended.is_empty();
        for (run, status) in ended {
            let Some(c) = self.children.remove(&run) else {
                continue;
            };
            // Anything left in the group (a harness the executor left behind) is stopped too,
            // with the same escalation.
            kill_group(c.pid, libc::SIGTERM);
            self.stragglers
                .push((c.pid, c.stopping.unwrap_or_else(Instant::now)));
            let dirs = RunDirs::new(&self.work_root, run);
            // (A pod never writes these node-side marks; a k8s node offers `needs_login` anyway.)
            if let Ok(h) = std::fs::read_to_string(dirs.root.join(exec::AUTH_FAILED_MARK)) {
                eprintln!("axl node: {h} is signed out; not offered until it signs in again");
                self.needs_login.insert(h, Instant::now());
            }
            // A pod's run directory is not on the node: `exec-run` exits 0 only once it
            // reported the run's end, so kubectl's 0 is the marker.
            let finished = match &pods {
                Some(_) => status.success(),
                None => dirs.root.join(exec::FINISHED_MARK).exists(),
            };
            eprintln!("axl node: run {run} ended ({status})");
            if docker {
                docker::remove(run).await;
            }
            if let Some(k) = &pods {
                // A remote API call: never block the loop on it.
                tokio::spawn(k8s::remove(k.clone(), run));
            }
            if !finished && (c.stopping.is_none() || c.limit_hit) {
                let code = status.code().unwrap_or(-1);
                let error = if c.limit_hit {
                    let mins = run_limit(&self.cfg).map_or(0, |d| d.as_secs() / 60);
                    format!("stopped at this node's run limit ({mins} min)")
                } else if pods.is_some() {
                    k8s::exit_error(code)
                } else {
                    "executor crashed".into()
                };
                let report = wire::FinishReport {
                    // kubectl's exit code is the pod's.
                    exit_code: if pods.is_some() && !c.limit_hit {
                        code
                    } else {
                        -1
                    },
                    error: Some(error),
                    ..wire::FinishReport::default()
                };
                match self
                    .api
                    .finish(run, &c.claim.token, c.claim.epoch, &report)
                    .await
                {
                    Ok(()) | Err(ApiError::Lost) => {}
                    Err(e) => eprintln!("axl node: could not report run {run}: {e}"),
                }
            }
            for d in [&dirs.tmp, &dirs.cfg] {
                let _ = std::fs::remove_dir_all(d);
            }
        }
        any
    }

    /// Run directories older than `keep_workdir_hours` that no live run uses.
    fn clean_old(&self) {
        let keep = Duration::from_secs(u64::from(self.keep_workdir_hours) * 3600);
        let Ok(entries) = std::fs::read_dir(&self.work_root) else {
            return;
        };
        for e in entries.flatten() {
            let Ok(run) = e.file_name().to_string_lossy().parse::<Uuid>() else {
                continue;
            };
            if self.children.contains_key(&run) {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age >= keep);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

/// Removes `tmp/` and `cfg/` of every run directory: a crash may have left them.
fn wipe_scratch(work_root: &Path) {
    let Ok(entries) = std::fs::read_dir(work_root) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().parse::<Uuid>().is_ok() {
            for sub in ["tmp", "cfg"] {
                let _ = std::fs::remove_dir_all(e.path().join(sub));
            }
        }
    }
}

/// Reads the hint stream forever, reconnecting; hints go to `tx`.
async fn stream_hints(api: NodeApi, token: String, tx: mpsc::UnboundedSender<StreamHint>) {
    use futures_util::StreamExt;
    loop {
        if let Ok(res) = api.stream(&token).await {
            let mut parser = crate::bridge::sse::SseParser::default();
            let mut body = res.bytes_stream();
            while let Some(Ok(chunk)) = body.next().await {
                for (_, data) in parser.push(&chunk) {
                    if let Ok(hint) = serde_json::from_str::<StreamHint>(&data)
                        && tx.send(hint).is_err()
                    {
                        return;
                    }
                }
            }
        }
        tokio::time::sleep(STREAM_RETRY).await;
    }
}

/// `axl node run`: the daemon, until `SIGTERM` or Ctrl-C. The exit code.
pub async fn run(home: &Path) -> i32 {
    let (cfg, token) = match (NodeConfig::load(home), config::read_token(home)) {
        (Ok(c), Ok(t)) => (c, t),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("axl node: {e}");
            return 1;
        }
    };
    let exe = match exec::self_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("axl node: cannot find this axl: {e}");
            return 1;
        }
    };
    let work_root = cfg.work_root(home);
    if let Err(e) = std::fs::create_dir_all(&work_root) {
        eprintln!("axl node: cannot create {}: {e}", work_root.display());
        return 1;
    }
    // Absolute: a container mounts the run directory at the same path.
    let work_root = std::fs::canonicalize(&work_root).unwrap_or(work_root);
    // One daemon per work root, held until it exits: a second one would wipe the scratch of
    // the first one's live runs.
    let lock_path = work_root.join(".node.lock");
    let _lock = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(std::fs::TryLockError::Error)
        .and_then(|f| f.try_lock().map(|()| f))
    {
        Ok(f) => f,
        Err(std::fs::TryLockError::WouldBlock) => {
            eprintln!(
                "axl node: another axl node is already running here ({} is locked)",
                lock_path.display()
            );
            return 1;
        }
        Err(std::fs::TryLockError::Error(e)) => {
            eprintln!("axl node: cannot lock {}: {e}", lock_path.display());
            return 1;
        }
    };
    wipe_scratch(&work_root);
    // What a crashed daemon's runs left: containers by label, recipe runs by journal.
    if cfg.executor() == config::DOCKER {
        docker::sweep(&cfg).await;
    }
    if let (config::K8S, Some(k)) = (cfg.executor(), &cfg.k8s) {
        k8s::sweep(&cfg, k).await;
    }
    let startup_retries = recipe::sweep(&cfg, &work_root).await;
    let api = NodeApi::new(&cfg.server_url);
    eprintln!(
        "axl node {}: {} on {} ({}, {} executor, capacity {})",
        crate::version::VERSION,
        cfg.name,
        cfg.server_url,
        cfg.permission_profile,
        cfg.executor(),
        cfg.capacity
    );
    let mut d = Daemon {
        home: home.to_path_buf(),
        api: api.clone(),
        token: token.clone(),
        exe,
        work_root,
        children: HashMap::new(),
        cleanup_tasks: HashMap::new(),
        cleanup_retry_at: HashMap::new(),
        offers: Vec::new(),
        needs_login: HashMap::new(),
        probed_at: Instant::now(),
        stragglers: Vec::new(),
        drain: NodeState::load(home).is_some_and(|s| s.drain),
        keep_workdir_hours: 24,
        last_error: None,
        cfg,
    };
    for (run, at) in startup_retries {
        let seconds = at.saturating_sub(unix_now());
        if seconds > 0 {
            d.cleanup_retry_at
                .insert(run, Instant::now() + Duration::from_secs(seconds));
        }
    }
    d.probe().await;
    let (tx, mut hints) = mpsc::unbounded_channel();
    let stream = tokio::spawn(stream_hints(api, token, tx));
    let mut beat = tokio::time::interval(tick());
    let mut reap = tokio::time::interval(Duration::from_millis(500));
    let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    else {
        eprintln!("axl node: cannot listen for SIGTERM");
        return 1;
    };
    loop {
        tokio::select! {
            _ = beat.tick() => {
                // A k8s probe starts pods and may take minutes: never while runs need heartbeats.
                let idle = d.cfg.executor() != config::K8S || d.children.is_empty();
                if idle && d.probed_at.elapsed() >= reprobe(&d.cfg) {
                    d.probe().await;
                }
                d.heartbeat().await;
                d.claim().await;
                d.clean_old();
            }
            Some(hint) = hints.recv() => match hint.kind.as_str() {
                "run_queued" => d.claim().await,
                "run_cancel" => {
                    let runs: Vec<Uuid> = d
                        .children
                        .iter()
                        .filter(|(id, c)| {
                            hint.run == Some(**id)
                                || hint.task.is_some_and(|t| t == c.claim.task)
                        })
                        .map(|(id, _)| *id)
                        .collect();
                    for r in runs {
                        d.stop(r, "cancelled");
                    }
                }
                "node_drain" => {
                    // Durable state comes with the next heartbeat; act on the hint now.
                    if let Some(drain) = hint.drain {
                        d.drain = drain;
                    }
                    d.heartbeat().await;
                    d.claim().await;
                }
                _ => {}
            },
            _ = reap.tick() => {
                if d.reap().await {
                    d.heartbeat().await;
                    d.claim().await;
                }
                d.retry_recipe_cleanup().await;
            }
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    stream.abort();
    // The runs end with the daemon: their leases lapse and the server retries them.
    d.shutdown().await;
    eprintln!("axl node: stopped");
    0
}

impl Daemon {
    /// Stops every run's group: `SIGTERM`, then `SIGKILL` for what is left after the grace.
    async fn shutdown(&mut self) {
        let runs: Vec<Uuid> = self.children.keys().copied().collect();
        let mut groups: Vec<u32> = self.stragglers.iter().map(|(p, _)| *p).collect();
        for c in self.children.values() {
            kill_group(c.pid, libc::SIGTERM);
            groups.push(c.pid);
        }
        let deadline = Instant::now() + KILL_GRACE;
        while Instant::now() < deadline {
            self.children
                .retain(|_, c| matches!(c.proc.try_wait(), Ok(None)));
            // A straggler group that has no process left (`ESRCH`) needs no grace.
            self.stragglers.retain(|(p, _)| {
                // SAFETY: signal 0 only checks that the group exists.
                let probe = unsafe { libc::kill(-(*p as i32), 0) };
                probe == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            });
            if self.children.is_empty() && self.stragglers.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        for g in groups {
            kill_group(g, libc::SIGKILL);
        }
        if self.cfg.executor() == config::DOCKER {
            for run in &runs {
                docker::remove(*run).await;
            }
        }
        if let (config::K8S, Some(k)) = (self.cfg.executor(), &self.cfg.k8s) {
            for run in runs {
                k8s::remove(k.clone(), run).await;
            }
        }
    }
}

/// `axl node enroll`: redeems a node code, writes `node.toml` and `node-token`.
pub async fn enroll(
    home: &Path,
    code: &str,
    name: Option<&str>,
    server: &str,
    out: &mut dyn Write,
) -> Result<(), String> {
    let name = name
        .map(str::to_string)
        .unwrap_or_else(|| crate::bridge::sanitize_label(&crate::bridge::short_hostname()));
    let enrolled = NodeApi::new(server)
        .enroll(code.trim(), &name)
        .await
        .map_err(|e| e.to_string())?;
    // A re-enrollment keeps the node's other settings.
    let mut cfg = NodeConfig::load(home).unwrap_or_else(|_| NodeConfig::new(server, &name));
    cfg.server_url = server.trim_end_matches('/').to_string();
    cfg.name = name.clone();
    cfg.node_id = enrolled.node_id;
    config::write_token(home, &enrolled.token)?;
    cfg.save(home)?;
    let _ = std::fs::remove_file(NodeState::path(home));
    let _ = writeln!(
        out,
        "axl: enrolled this machine as node {name} on {}",
        cfg.server_url
    );
    let _ = writeln!(
        out,
        "axl: settings in {} ({} runs at once, {} permissions)",
        NodeConfig::path(home).display(),
        cfg.capacity,
        cfg.permission_profile
    );
    let _ = writeln!(
        out,
        "axl: next, run `axl service install --node` (or `axl node run` in the foreground)"
    );
    Ok(())
}

/// `axl node drain` / `undrain`: an immediate heartbeat with `drain`, from the daemon's last
/// state (so the offers it reported stay as they were).
pub async fn drain(home: &Path, on: bool, out: &mut dyn Write) -> Result<(), String> {
    let cfg = NodeConfig::load(home)?;
    let token = config::read_token(home)?;
    let mut state = NodeState::load(home).unwrap_or_default();
    let mut body = state.heartbeat.clone();
    if state.updated_at.is_empty() {
        body.capacity = cfg.capacity;
        body.permission_profile = cfg.permission_profile.clone();
        body.version = crate::version::VERSION.to_string();
    }
    body.drain = Some(on);
    let reply = NodeApi::new(&cfg.server_url)
        .heartbeat(&token, &body)
        .await
        .map_err(|e| e.to_string())?;
    state.drain = reply.drain;
    let _ = state.save(home);
    let _ = writeln!(
        out,
        "axl: node {} {}",
        cfg.name,
        if reply.drain {
            "is draining: it takes no new runs; running ones finish"
        } else {
            "takes runs again"
        }
    );
    Ok(())
}

/// `axl node status`: the settings and what the daemon last reported.
pub fn status(home: &Path, out: &mut dyn Write) -> Result<(), String> {
    let cfg = NodeConfig::load(home)?;
    let _ = writeln!(out, "node:        {}", cfg.name);
    let _ = writeln!(out, "server:      {}", cfg.server_url);
    let _ = writeln!(
        out,
        "permissions: {}",
        if cfg.full() {
            "full: no prompts, no sandbox"
        } else {
            "sandboxed: edits and listed commands only"
        }
    );
    let _ = writeln!(out, "executor:    {}", cfg.executor());
    let _ = writeln!(out, "work root:   {}", cfg.work_root(home).display());
    if let Some((_, recipe)) = cfg.recipe() {
        let hooks = recipe.suspend.is_some() && recipe.resume.is_some();
        let _ = writeln!(
            out,
            "recipe capabilities: idle_stop={}, persist_on_stop={}, memory_pause={}, suspend/resume={}",
            enabled(recipe.idle_stop),
            enabled(recipe.persist_on_stop),
            enabled(recipe.memory_pause),
            if hooks { "available" } else { "unavailable" }
        );
    }
    if let Ok(entries) = std::fs::read_dir(recipe::Journal::dir(&cfg.work_root(home))) {
        for e in entries.flatten() {
            let Ok(bytes) = std::fs::read(e.path()) else {
                continue;
            };
            let Ok(entry) = serde_json::from_slice::<recipe::Journal>(&bytes) else {
                continue;
            };
            if entry.destroy_attempts == 0 {
                let _ = writeln!(
                    out,
                    "journal:     {} (a recipe run not yet destroyed)",
                    e.path().display()
                );
            } else {
                let wait = entry.retry_in_seconds().unwrap_or_default();
                let _ = writeln!(
                    out,
                    "destroy retry: run {} (attempt {}, next in {}s)",
                    entry.run, entry.destroy_attempts, wait
                );
            }
        }
    }
    let Some(state) = NodeState::load(home) else {
        let _ = writeln!(
            out,
            "daemon:      has not run yet (`axl service install --node`)"
        );
        return Ok(());
    };
    let running = pid_alive(state.pid);
    let _ = writeln!(
        out,
        "daemon:      {} (last heartbeat {})",
        if running { "running" } else { "not running" },
        state.updated_at
    );
    let hb = &state.heartbeat;
    let _ = writeln!(
        out,
        "capacity:    {} of {} busy{}",
        hb.capacity.saturating_sub(hb.free),
        hb.capacity,
        if state.drain { ", draining" } else { "" }
    );
    if hb.harnesses.is_empty() {
        let _ = writeln!(out, "harnesses:   none offered");
    }
    for h in &hb.harnesses {
        let _ = writeln!(
            out,
            "harness:     {} {} ({})",
            h.name,
            h.version,
            if h.signed_in() {
                "signed in"
            } else {
                "needs sign-in"
            }
        );
    }
    for r in &hb.active {
        let _ = writeln!(out, "run:         {} (epoch {})", r.run, r.epoch);
    }
    Ok(())
}

fn enabled(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// `axl uninstall`'s node part: drain, wait for the active runs (unless `force`), remove the
/// node unit and the Codex fleet profile. Nothing to do on a machine that is not a node.
pub async fn uninstall(
    home: &Path,
    ctl: Option<&dyn crate::daemon::ServiceControl>,
    force: bool,
    out: &mut dyn Write,
) -> Result<(), String> {
    let profile =
        harness::codex_profile_path(&harness::codex_home(home, &|k| std::env::var(k).ok()));
    if !NodeConfig::path(home).exists() && !profile.exists() {
        return Ok(());
    }
    if NodeConfig::path(home).exists() {
        if let Err(e) = drain(home, true, out).await {
            let _ = writeln!(out, "axl: could not drain the node: {e}");
        }
        let poll = Duration::from_secs(5).min(tick());
        while let Some(state) = NodeState::load(home).filter(|_| !force) {
            if state.heartbeat.active.is_empty() || !pid_alive(state.pid) {
                break;
            }
            let _ = writeln!(
                out,
                "axl: waiting for {} fleet run(s) to finish (--force stops waiting)",
                state.heartbeat.active.len()
            );
            tokio::time::sleep(poll).await;
        }
        if let Some(ctl) = ctl {
            ctl.uninstall().map_err(|e| e.to_string())?;
            let _ = writeln!(out, "axl: node service removed");
        }
    }
    match std::fs::remove_file(&profile) {
        Ok(()) => {
            let _ = writeln!(out, "axl: removed {}", profile.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot remove {}: {e}", profile.display())),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_runs_stop_at_8_hours_recipes_at_their_own_limit_local_never() {
        let mut cfg = NodeConfig::new("https://axle.example", "mini");
        assert_eq!(run_limit(&cfg), None);
        cfg.executor = Some("docker".into());
        assert_eq!(run_limit(&cfg), Some(Duration::from_secs(8 * 3600)));
        cfg.executor = Some("k8s".into());
        let mut k = config::K8sConfig::new("axl", "runner:1");
        cfg.k8s = Some(k.clone());
        assert_eq!(run_limit(&cfg), Some(Duration::from_secs(8 * 3600)));
        k.active_deadline_secs = Some(3600);
        cfg.k8s = Some(k);
        assert_eq!(run_limit(&cfg), Some(Duration::from_secs(3600)));
        assert_eq!(reprobe(&cfg), k8s::REPROBE);
        cfg.executor = Some("vm".into());
        cfg.recipe.insert(
            "vm".into(),
            config::RecipeConfig {
                start: "x".into(),
                max_session_minutes: Some(90),
                ..Default::default()
            },
        );
        assert_eq!(run_limit(&cfg), Some(Duration::from_secs(90 * 60)));
    }
}
