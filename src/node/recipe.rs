//! The recipe executor: a run in an environment the owner's own scripts make and remove.
//! `axl node exec-recipe --run R` (the daemon's child, leading its own session) journals the
//! run, runs `create` (its first output line is the target), then `start` with the claim on
//! its stdin, then `destroy`, which runs on every path: a finish, a failed or timed-out
//! `create`, a cancel (`SIGTERM`), and, from the journal, after this process or the daemon died.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::signal::unix::{Signal, SignalKind, signal};
use uuid::Uuid;

use super::api::NodeApi;
use super::config::{NodeConfig, RecipeConfig};
use super::exec::{ExecInput, FINISHED_MARK};
use super::harness::RunDirs;
use crate::shared::fleet as wire;

/// After `SIGTERM`, how long `start` gets before it is killed and `destroy` runs (the daemon
/// kills the whole group 10 s after its `SIGTERM`).
const START_GRACE: Duration = Duration::from_secs(5);

/// `<work_root>/.journal/<run>.json` (0600): what a later daemon needs to clean up. No token,
/// no script text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub run: Uuid,
    /// The recipe's name.
    pub executor: String,
    pub target: Option<String>,
    /// The process group of `exec-recipe` (its pid: it leads its session).
    pub pgid: u32,
    /// The process group of the script running now (`create`), journaled before it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_pgid: Option<u32>,
    /// That group leader's start time (`ps -o lstart=`): an `exec` keeps it, a reused pid
    /// does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_started: Option<String>,
}

impl Journal {
    pub fn dir(work_root: &Path) -> PathBuf {
        work_root.join(".journal")
    }

    pub fn path(work_root: &Path, run: Uuid) -> PathBuf {
        Self::dir(work_root).join(format!("{run}.json"))
    }

    pub fn load(work_root: &Path, run: Uuid) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(Self::path(work_root, run)).ok()?).ok()
    }

    fn save(&self, work_root: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(Self::dir(work_root))?;
        let bytes = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        crate::client::config::write_private(&Self::path(work_root, self.run), &bytes)
    }
}

/// Runs `text` with `sh -c` in its own process group (stderr goes to the node log); the whole
/// group is killed past `timeout` or on `term`. With a journal `entry`, the group is journaled
/// before the script starts (it waits on its stdin until then), and the first line it prints
/// becomes the entry's target as soon as it is printed, whatever happens after.
async fn script(
    text: &str,
    env: &[(&str, String)],
    timeout: Duration,
    term: Option<&mut Signal>,
    mut entry: Option<(&mut Journal, &Path)>,
) -> Result<(), String> {
    use tokio::io::AsyncBufReadExt;
    let mut child = tokio::process::Command::new("sh")
        // The gate: `exec` keeps the pid, so the journaled group is the script's.
        .args([
            "-c",
            "read -r _ || exit 1; exec sh -c \"$1\" axl-recipe",
            "axl-recipe",
            text,
        ])
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .env_remove(crate::session_mode::SESSION_ENV)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start: {e}"))?;
    let pgid = child.id().unwrap_or(0);
    if let Some((e, root)) = entry.as_mut() {
        e.script_pgid = Some(pgid);
        e.script_started = start_time(pgid);
        if let Err(err) = e.save(root) {
            super::kill_group(pgid, libc::SIGKILL);
            return Err(format!("could not be journaled: {err}"));
        }
    }
    if let Some(mut gate) = child.stdin.take() {
        let _ = gate.write_all(b"\n").await;
    }
    let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("piped")).lines();
    let read = async {
        let mut target = None;
        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim();
            if target.is_none() && !line.is_empty() {
                target = Some(line.to_string());
                if let Some((e, root)) = entry.as_mut() {
                    e.target = target.clone();
                    let _ = e.save(root);
                }
            } else if !line.is_empty() {
                eprintln!("{line}");
            }
        }
        child.wait().await
    };
    let stopped = async {
        match term {
            Some(t) => t.recv().await,
            None => std::future::pending().await,
        }
    };
    let killed = |why: String| {
        super::kill_group(pgid, libc::SIGKILL);
        Err(why)
    };
    let result = tokio::select! {
        status = read => match status {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(format!("exited with {}", s.code().unwrap_or(-1))),
            Err(e) => Err(e.to_string()),
        },
        _ = tokio::time::sleep(timeout) => killed(format!("timed out after {} s", timeout.as_secs())),
        _ = stopped => killed("was stopped".into()),
    };
    if let Some((e, root)) = entry {
        e.script_pgid = None;
        e.script_started = None;
        let _ = e.save(root);
    }
    result
}

/// Stops a journaled script's group left running: `SIGTERM`, then `SIGKILL` after the grace.
async fn stop_script(entry: &Journal) {
    let Some(pgid) = entry.script_pgid.filter(|&p| p > 1) else {
        return;
    };
    // SAFETY: signal 0 to a group only checks that it exists.
    let exists = || unsafe { libc::kill(-(pgid as i32), 0) } == 0;
    // A live leader must be the one journaled (same start time, whatever it exec'd since):
    // its pid may have been reused. With the leader gone, a group that still has members
    // is ours: a pgid is not reused while any member lives.
    if !exists() || (super::pid_alive(pgid) && start_time(pgid) != entry.script_started) {
        return;
    }
    eprintln!(
        "axl node: stopping the leftover script of run {}",
        entry.run
    );
    super::kill_group(pgid, libc::SIGTERM);
    let deadline = std::time::Instant::now() + super::KILL_GRACE;
    while exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    super::kill_group(pgid, libc::SIGKILL);
}

/// The scripts' environment.
fn script_env(run: Uuid, dirs: &RunDirs, target: Option<&str>) -> Vec<(&'static str, String)> {
    let mut env = vec![
        (wire::RUN_ENV, run.to_string()),
        ("AXL_RUN_DIR", dirs.root.display().to_string()),
        ("AXL_RECIPE_TARGET", target.unwrap_or_default().to_string()),
    ];
    if let Ok(axl) = super::exec::self_exe() {
        env.push(("AXL", axl.display().to_string()));
    }
    env
}

/// Runs `destroy` for `entry`; the journal entry goes once it succeeded.
async fn destroy(recipe: &RecipeConfig, work_root: &Path, entry: &Journal) {
    let dirs = RunDirs::new(work_root, entry.run);
    if let Some(text) = recipe.destroy.as_deref() {
        let env = script_env(entry.run, &dirs, entry.target.as_deref());
        let timeout = Duration::from_secs(recipe.destroy_timeout_secs);
        if let Err(e) = script(text, &env, timeout, None, None).await {
            eprintln!(
                "axl node: destroy of run {} failed ({e}); kept in {} for the next start",
                entry.run,
                Journal::path(work_root, entry.run).display()
            );
            return;
        }
    }
    let _ = std::fs::remove_file(Journal::path(work_root, entry.run));
}

/// `destroy` from a journal entry whose `exec-recipe` is gone (the daemon's fallback).
pub async fn destroy_orphan(cfg: NodeConfig, work_root: PathBuf, entry: Journal) {
    let Some(recipe) = cfg.recipe.get(&entry.executor) else {
        eprintln!(
            "axl node: run {} used recipe {}, which node.toml no longer has; remove its \
             environment by hand and delete {}",
            entry.run,
            entry.executor,
            Journal::path(&work_root, entry.run).display()
        );
        return;
    };
    stop_script(&entry).await;
    destroy(recipe, &work_root, &entry).await;
}

/// At start-up: stops what a crashed daemon's recipe runs left and destroys their environments.
pub async fn sweep(cfg: &NodeConfig, work_root: &Path) {
    let Ok(entries) = std::fs::read_dir(Journal::dir(work_root)) else {
        return;
    };
    for e in entries.flatten() {
        let Some(entry) = std::fs::read(e.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Journal>(&b).ok())
        else {
            continue;
        };
        // Only a live `exec-recipe` for this run: the pid may have been reused.
        if super::pid_alive(entry.pgid) && is_recipe_process(entry.pgid, entry.run) {
            eprintln!("axl node: stopping leftover run {}", entry.run);
            super::kill_group(entry.pgid, libc::SIGKILL);
        }
        eprintln!(
            "axl node: destroying the environment of leftover run {}",
            entry.run
        );
        destroy_orphan(cfg.clone(), work_root.to_path_buf(), entry).await;
    }
}

fn is_recipe_process(pid: u32, run: Uuid) -> bool {
    let a = process_args(pid);
    a.contains("exec-recipe") && a.contains(&run.to_string())
}

/// When `pid` started, as `ps` prints it; `None` when it is gone.
fn start_time(pid: u32) -> Option<String> {
    let t = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let t = String::from_utf8_lossy(&t.stdout).trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn process_args(pid: u32) -> String {
    std::process::Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// `axl node exec-recipe --run R`; the process exit code.
pub async fn exec_recipe(home: &Path, run: Uuid) -> i32 {
    let mut input = Vec::new();
    let claim = match std::io::stdin()
        .read_to_end(&mut input)
        .ok()
        .and_then(|_| serde_json::from_slice::<ExecInput>(&input).ok())
    {
        Some(i) if i.claim.run == run => i.claim,
        _ => {
            eprintln!("axl node exec-recipe: stdin is not run {run}'s claim");
            return 2;
        }
    };
    let cfg = match NodeConfig::load(home) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("axl node exec-recipe: {e}");
            return 2;
        }
    };
    let Some((name, recipe)) = cfg.recipe() else {
        eprintln!("axl node exec-recipe: this node's executor is not a recipe");
        return 2;
    };
    let Ok(mut term) = signal(SignalKind::terminate()) else {
        eprintln!("axl node exec-recipe: cannot listen for SIGTERM");
        return 2;
    };
    let work_root = cfg.work_root(home);
    let dirs = RunDirs::new(&work_root, run);
    let mut entry = Journal {
        run,
        executor: name.to_string(),
        target: None,
        pgid: std::process::id(),
        script_pgid: None,
        script_started: None,
    };
    // Before `create`, so a crash at any later point leaves what `destroy` needs.
    if let Err(e) = std::fs::create_dir_all(&dirs.root).and_then(|()| entry.save(&work_root)) {
        eprintln!("axl node exec-recipe: cannot journal run {run}: {e}");
        return 2;
    }
    let created = match recipe.create.as_deref() {
        None => Ok(()),
        Some(text) => {
            let env = script_env(run, &dirs, None);
            let timeout = Duration::from_secs(recipe.create_timeout_secs);
            let journal = Some((&mut entry, work_root.as_path()));
            script(text, &env, timeout, Some(&mut term), journal).await
        }
    };
    match created {
        Err(e) => {
            let report = wire::FinishReport {
                exit_code: -1,
                error: Some(format!("recipe {name}: create {e}")),
                ..wire::FinishReport::default()
            };
            let api = NodeApi::new(&cfg.server_url);
            if api
                .finish(run, &claim.token, claim.epoch, &report)
                .await
                .is_ok()
            {
                let _ = std::fs::write(dirs.root.join(FINISHED_MARK), b"");
            }
        }
        Ok(()) => {
            // `start` exits 0 only when `exec-run` reported the run (`exec::UNREPORTED`).
            if start(recipe, &dirs, &entry, &input, &mut term).await {
                let _ = std::fs::write(dirs.root.join(FINISHED_MARK), b"");
            }
        }
    }
    drop(input);
    destroy(recipe, &work_root, &entry).await;
    0
}

/// Runs `start` (in this process group, so the daemon's signals reach it) with `input` on its
/// stdin; `true` when it exited 0.
async fn start(
    recipe: &RecipeConfig,
    dirs: &RunDirs,
    entry: &Journal,
    input: &[u8],
    term: &mut Signal,
) -> bool {
    let env = script_env(entry.run, dirs, entry.target.as_deref());
    let spawned = tokio::process::Command::new("sh")
        .args([
            "-c",
            &recipe.start,
            &super::docker::container_name(entry.run),
        ])
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .env_remove(crate::session_mode::SESSION_ENV)
        .stdin(std::process::Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            eprintln!("axl node exec-recipe: cannot run start: {e}");
            return false;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input).await;
    }
    tokio::select! {
        s = child.wait() => s.is_ok_and(|s| s.success()),
        _ = term.recv() => {
            // The daemon signalled the whole group; give `start` a moment, then end it.
            if tokio::time::timeout(START_GRACE, child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
            false
        }
    }
}
