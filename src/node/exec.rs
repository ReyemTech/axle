//! `axl node exec-run --run R` (plan §7.5): one run, as the daemon's child in its own
//! session. The claim (with the run token) arrives on stdin, never argv. Prepare the run
//! directory, clone, start the harness with the run's environment, stream its output to the
//! server, then finish and wipe the scratch directories.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use super::api::{ApiError, GitTokenReply, NodeApi};
use super::config::NodeConfig;
use super::harness::{self, LaunchEnv, RunDirs};
use crate::shared::fleet::{self as wire, ClaimedRun, LogChunk, LogUpload};

/// Marker files the executor leaves in the run directory for the daemon.
pub const FINISHED_MARK: &str = "finished";
pub const AUTH_FAILED_MARK: &str = "auth_failed";
/// `exec-run`'s exit code when it could not report how the run ended: whoever started it
/// (the daemon, a recipe's `start`) must report it instead.
pub const UNREPORTED: i32 = 3;

/// Log batches go up at least this often.
const FLUSH_EVERY: Duration = Duration::from_secs(2);
/// A batch is sent once its JSON text reaches this size (the server takes 64 KiB a body).
const BATCH_BYTES: usize = 32 * 1024;
/// Output kept for the auth patterns (plan §9.5).
const TAIL_BYTES: usize = 64 * 1024;
/// The tail sent with `finish`.
const FINISH_TAIL_BYTES: usize = 16 * 1024;
/// Output kept while the server cannot take it.
const PENDING_MAX: usize = 1024 * 1024;
/// Tries for the last log batch and for `finish`.
const FINAL_TRIES: u32 = 5;
/// A lost run's group gets `SIGKILL` this long after `SIGTERM` (as the daemon's cancel).
const KILL_GRACE: Duration = Duration::from_secs(10);
/// Lines queued for the uploader; past this, lines are dropped (and counted), never blocking
/// the pipe readers, so a slow server cannot stall the harness.
const LOG_QUEUE: usize = 1024;
/// After the harness exits, how long its output may still drain (a background process can
/// hold the pipes open forever); the daemon stops what is left of the group.
const DRAIN_GRACE: Duration = Duration::from_secs(3);

/// What an executor reads on stdin: the claim, and, where no `node.toml` is at hand (inside a
/// container or a recipe's environment), the node settings to run it with.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ExecInput {
    #[serde(flatten)]
    pub claim: ClaimedRun,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeConfig>,
}

/// This process's own binary, canonical: the run's `mcp.json`, the credential helper and the
/// `gh` shim name it, never another `axl` found on `PATH` (plan §1.4).
pub fn self_exe() -> std::io::Result<PathBuf> {
    std::fs::canonicalize(std::env::current_exe()?)
}

/// `s` cut to at most `max` bytes, on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The last `max` bytes of `s`, on a character boundary.
fn tail_of(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Single-quoted for `sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Masks the secrets this run knows (its token, the GitHub token) in a log line.
#[derive(Clone, Default)]
struct Masks(Arc<Mutex<Vec<String>>>);

impl Masks {
    /// Registers `secret`, and for text that spans lines or is JSON (a credential file) also
    /// each line and each JSON string in it: log lines are masked one at a time. Each part is
    /// masked as written and as it reads inside a JSON string (a harness's JSON output).
    fn add(&self, secret: &str) {
        let mut parts = vec![secret.to_string()];
        parts.extend(secret.lines().map(|l| l.trim().to_string()));
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(secret) {
            json_strings(&value, &mut parts);
        }
        let mut masks = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for part in parts {
            // Always `"…"`: the escaped text between the quotes.
            let quoted = serde_json::to_string(&part).unwrap_or_default();
            let escaped = quoted
                .get(1..quoted.len().saturating_sub(1))
                .unwrap_or_default()
                .to_string();
            for s in [part, escaped] {
                if s.len() >= 8 && !masks.contains(&s) {
                    masks.push(s);
                }
            }
        }
        // Longest first, so a whole value is masked before a part of it.
        masks.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }

    fn apply(&self, line: &str) -> String {
        let mut out = line.to_string();
        for s in self.0.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            out = out.replace(s.as_str(), "<redacted>");
        }
        out
    }

    fn clear(&self) {
        use secrecy::zeroize::Zeroize;
        let mut secrets = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for secret in secrets.iter_mut() {
            secret.zeroize();
        }
        secrets.clear();
    }
}

/// Every string in `value`, each also split into its lines.
fn json_strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => {
            out.push(s.clone());
            out.extend(s.lines().map(|l| l.trim().to_string()));
        }
        serde_json::Value::Array(a) => a.iter().for_each(|v| json_strings(v, out)),
        serde_json::Value::Object(o) => o.values().for_each(|v| json_strings(v, out)),
        _ => {}
    }
}

/// Lines not yet accepted by the server. A failed upload keeps them for the next try.
struct Upload {
    api: NodeApi,
    run: uuid::Uuid,
    token: String,
    epoch: i64,
    batch: std::collections::VecDeque<LogChunk>,
    size: usize,
    capped: bool,
    lost: tokio::sync::watch::Sender<bool>,
}

impl Upload {
    fn push(&mut self, chunk: LogChunk) {
        if self.capped {
            return;
        }
        self.size += chunk.text.len() + 32;
        self.batch.push_back(chunk);
        // A long outage: keep the newest lines only.
        while self.size > PENDING_MAX {
            match self.batch.pop_front() {
                Some(c) => self.size -= c.text.len() + 32,
                None => break,
            }
        }
    }

    /// Sends what is pending, `BATCH_BYTES` at a time; `false` when an upload failed (the
    /// lines stay pending).
    async fn flush(&mut self) -> bool {
        while !self.batch.is_empty() && !self.capped {
            let mut take = 0;
            let mut bytes = 0;
            for c in &self.batch {
                if take > 0 && bytes + c.text.len() + 32 > BATCH_BYTES {
                    break;
                }
                bytes += c.text.len() + 32;
                take += 1;
            }
            let upload = LogUpload {
                chunks: self.batch.iter().take(take).cloned().collect(),
            };
            match self
                .api
                .log(self.run, &self.token, self.epoch, &upload)
                .await
            {
                Ok(reply) => {
                    self.batch.drain(..take);
                    self.size = self.size.saturating_sub(bytes);
                    self.capped = reply.capped;
                }
                Err(ApiError::Lost) => {
                    let _ = self.lost.send(true);
                    self.capped = true;
                }
                Err(e) => {
                    eprintln!("axl node: could not upload run output (kept for a retry): {e}");
                    return false;
                }
            }
        }
        true
    }
}

/// The run's output: masked and cut lines, batched to the server, and the tail kept here.
struct Logger {
    tx: Option<mpsc::Sender<(&'static str, String)>>,
    /// Bytes dropped since the uploader last noted it, with the queue full.
    dropped: Arc<std::sync::atomic::AtomicUsize>,
    masks: Masks,
    tail: Arc<Mutex<String>>,
    uploader: Option<tokio::task::JoinHandle<()>>,
    /// Set when the server answered `run_lost`.
    lost: tokio::sync::watch::Receiver<bool>,
}

impl Logger {
    fn start(api: NodeApi, claim: &ClaimedRun, masks: Masks) -> Self {
        let (tx, mut rx) = mpsc::channel::<(&'static str, String)>(LOG_QUEUE);
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let uploader_dropped = dropped.clone();
        let (lost_tx, lost) = tokio::sync::watch::channel(false);
        let (run, token, epoch) = (claim.run, claim.token.clone(), claim.epoch);
        let uploader = tokio::spawn(async move {
            let mut up = Upload {
                api,
                run,
                token,
                epoch,
                batch: std::collections::VecDeque::new(),
                size: 0,
                capped: false,
                lost: lost_tx,
            };
            let mut seq = 0i64;
            let mut last = Instant::now();
            let mut tick = tokio::time::interval(FLUSH_EVERY);
            loop {
                let got = tokio::select! {
                    got = rx.recv() => Some(got),
                    _ = tick.tick() => None,
                };
                let closed = matches!(got, Some(None));
                if let Some(text) = dropped_marker(&uploader_dropped) {
                    up.push(LogChunk {
                        seq,
                        stream: "node".into(),
                        text,
                    });
                    seq += 1;
                }
                if let Some(Some((stream, text))) = got {
                    up.push(LogChunk {
                        seq,
                        stream: stream.to_string(),
                        text,
                    });
                    seq += 1;
                }
                if closed {
                    // The last lines: a few tries, so a short outage loses nothing.
                    for attempt in 0..FINAL_TRIES {
                        if up.flush().await {
                            break;
                        }
                        if attempt + 1 < FINAL_TRIES {
                            tokio::time::sleep(FLUSH_EVERY).await;
                        }
                    }
                    return;
                }
                if up.size >= BATCH_BYTES || last.elapsed() >= FLUSH_EVERY {
                    last = Instant::now();
                    up.flush().await;
                }
            }
        });
        Self {
            tx: Some(tx),
            dropped,
            masks,
            tail: Arc::default(),
            uploader: Some(uploader),
            lost,
        }
    }

    fn line(&self, stream: &'static str, text: &str) {
        let masked = self.masks.apply(text);
        let line = cut(&masked, wire::LOG_LINE_MAX).to_string();
        {
            let mut tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
            tail.push_str(&line);
            tail.push('\n');
            if tail.len() > 2 * TAIL_BYTES {
                *tail = tail_of(&tail, TAIL_BYTES).to_string();
            }
        }
        if let Some(tx) = &self.tx
            && let Err(mpsc::error::TrySendError::Full((_, line))) = tx.try_send((stream, line))
        {
            self.dropped
                .fetch_add(line.len(), std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn node(&self, text: &str) {
        self.line("node", text);
    }

    fn tail(&self, max: usize) -> String {
        let tail = self.tail.lock().unwrap_or_else(|e| e.into_inner());
        tail_of(&tail, max).to_string()
    }

    /// Sends what is left.
    async fn close(&mut self) {
        self.tx.take();
        if let Some(u) = self.uploader.take() {
            let _ = u.await;
        }
    }
}

/// The note for output the queue had no room for, once (it resets the count).
fn dropped_marker(dropped: &std::sync::atomic::AtomicUsize) -> Option<String> {
    let n = dropped.swap(0, std::sync::atomic::Ordering::Relaxed);
    (n > 0).then(|| format!("{n} bytes of output dropped: the upload fell behind"))
}

/// The environment a run's git and harness get on top of the daemon's (plan §9.4).
fn run_env(
    claim: &ClaimedRun,
    cfg: &NodeConfig,
    axl: &Path,
    github: Option<&str>,
    shim_dir: Option<&Path>,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("AXL_SERVER_URL".to_string(), cfg.server_url.clone()),
        ("AXL_TOKEN".into(), claim.token.clone()),
        ("AXL_HOST".into(), format!("{}.f{}", cfg.name, claim.slot)),
        (wire::RUN_ENV.into(), claim.run.to_string()),
        (wire::EPOCH_ENV.into(), claim.epoch.to_string()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
    ];
    if let Some(token) = github {
        // The helper through env only, never `.git/config`; an empty `credential.helper`
        // first resets the machine's own helpers.
        env.extend([
            ("GIT_CONFIG_COUNT".into(), "2".into()),
            ("GIT_CONFIG_KEY_0".into(), "credential.helper".into()),
            ("GIT_CONFIG_VALUE_0".into(), String::new()),
            (
                "GIT_CONFIG_KEY_1".into(),
                "credential.https://github.com.helper".into(),
            ),
            (
                "GIT_CONFIG_VALUE_1".into(),
                format!(
                    "!{} node git-credential",
                    sh_quote(&axl.display().to_string())
                ),
            ),
            // Codex's login shell can put another `gh` ahead of the shim (spike S8).
            ("GH_TOKEN".into(), token.to_string()),
        ]);
    }
    if let Some(dir) = shim_dir {
        let path = std::env::var("PATH").unwrap_or_default();
        env.push(("PATH".into(), format!("{}:{path}", dir.display())));
    }
    env
}

/// The real `gh` on `PATH`, if any.
fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// `<tmp>/bin/gh`: refreshes `GH_TOKEN` from the run's App token, then runs the real `gh`.
fn write_gh_shim(dirs: &RunDirs, axl: &Path) -> std::io::Result<Option<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;
    let Some(real) = find_on_path("gh") else {
        return Ok(None);
    };
    let bin = dirs.tmp.join("bin");
    std::fs::create_dir_all(&bin)?;
    let script = format!(
        "#!/bin/sh\nt=\"$({} node git-credential --print-token 2>/dev/null)\" && export GH_TOKEN=\"$t\"\nexec {} \"$@\"\n",
        sh_quote(&axl.display().to_string()),
        sh_quote(&real.display().to_string()),
    );
    let path = bin.join("gh");
    std::fs::write(&path, script)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    Ok(Some(bin))
}

pub(super) fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// A skill name or one part of a file path a run writes: no separators, not `.` or `..`.
fn plain_part(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0']) && s.len() <= 255
}

/// Writes each skill's files under `<axle>/.claude/skills/<name>/`; how many skills were
/// written. The server checked names and paths; a part that would leave the folder is
/// skipped here too, as the text comes from third-party repositories.
fn write_skills(axle: &Path, skills: &[wire::BundleSkill]) -> std::io::Result<usize> {
    let root = axle.join(".claude/skills");
    make_private_dir(axle)?;
    let mut n = 0;
    let mut seen = std::collections::HashSet::new();
    // The server sends each name once; a repeat never overwrites the first.
    for s in skills
        .iter()
        .filter(|s| plain_part(&s.name) && seen.insert(s.name.as_str()))
    {
        let dir = root.join(&s.name);
        // Only a skill with its SKILL.md counts; the rest are skipped.
        if !s.files.iter().any(|(p, _)| p == "SKILL.md") {
            continue;
        }
        for (path, text) in &s.files {
            if !path.split('/').all(plain_part) {
                continue;
            }
            let file = dir.join(path);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::client::config::write_private(&file, text.as_bytes())?;
        }
        n += 1;
    }
    Ok(n)
}

/// How long one `claude plugin install` may take.
const PLUGIN_INSTALL_TIMEOUT: Duration = Duration::from_secs(300);

/// Installs `p` for this run only and checks the installed commit; the installed plugin's
/// folder, for `--plugin-dir`. The install runs with the run's own plugin directory
/// (`CLAUDE_CODE_PLUGIN_CACHE_DIR`) and a private `HOME` and `CLAUDE_CONFIG_DIR` under
/// `tmp/`, so it changes nothing in the machine's own Claude Code settings.
async fn install_plugin(
    cfg: &NodeConfig,
    dirs: &RunDirs,
    env: &[(String, String)],
    p: &wire::AutoPlugin,
    log: &Logger,
) -> Result<PathBuf, String> {
    use crate::shared::plugin_installs::{valid_commit, valid_name, valid_repo};
    let name = format!("{}@{}", p.plugin, p.repo);
    // Server text that reaches argv: an option-like or unpinned value is never passed.
    if !(valid_name(&p.plugin) && valid_repo(&p.repo) && valid_commit(&p.commit)) {
        return Err(format!("plugin {name}: not a valid pinned plugin"));
    }
    let cache = dirs.tmp.join("plugins");
    let home = dirs.tmp.join("plugin-home");
    for d in [&cache, &home.join(".claude")] {
        make_private_dir(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let marketplace = format!("{}#{}", p.repo, p.commit);
    log.node(&format!(
        "installing plugin {} from {marketplace}",
        p.plugin
    ));
    let run = tokio::process::Command::new(cfg.bin("claude-code"))
        .args([
            "plugin",
            "install",
            &p.plugin,
            "--marketplace",
            &marketplace,
        ])
        .args(["--scope", "user", "--json"])
        .current_dir(&dirs.tmp)
        .env_remove(crate::session_mode::SESSION_ENV)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("HOME", &home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CLAUDE_CODE_PLUGIN_CACHE_DIR", &cache)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(PLUGIN_INSTALL_TIMEOUT, run).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("plugin {name}: cannot run claude: {e}")),
        Err(_) => return Err(format!("plugin {name}: the install timed out")),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    for l in stdout
        .lines()
        .chain(String::from_utf8_lossy(&out.stderr).lines())
    {
        log.node(l);
    }
    let reply: serde_json::Value = stdout
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str(l.trim()).ok())
        .unwrap_or_default();
    let Some(id) = reply["pluginId"]
        .as_str()
        .filter(|_| out.status.success() && reply["outcome"] == "ok")
    else {
        let why = reply["message"].as_str().unwrap_or("no result");
        return Err(format!("plugin {name}: the install failed: {why}"));
    };
    let installed: serde_json::Value = std::fs::read(cache.join("installed_plugins.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let entry = &installed["plugins"][id][0];
    let (Some(sha), Some(dir)) = (
        entry["gitCommitSha"].as_str(),
        entry["installPath"].as_str(),
    ) else {
        return Err(format!("plugin {name}: no installed commit to check"));
    };
    // A short SHA matches its full one, as the session-start check reads them.
    let same = |c: &str| {
        let (a, b) = (c.to_ascii_lowercase(), sha.to_ascii_lowercase());
        b.len() >= 7 && (a.starts_with(&b) || b.starts_with(&a))
    };
    if !p.allowed.iter().any(|c| same(c)) {
        return Err(format!(
            "plugin {name}: installed commit {sha} is not the approved {}",
            p.commit
        ));
    }
    log.node(&format!("plugin {id} installed at {sha}"));
    Ok(PathBuf::from(dir))
}

/// The environment pairs to set and the variable names to remove for a run's credential.
type CredentialEnv = (Vec<(String, String)>, Vec<String>);

/// Validates, masks and materializes the one-run provider credential. The server can name
/// only a filename under this run's private config directory, never an absolute path.
fn prepare_provider_credential(
    credential: &wire::RunCredential,
    dirs: &RunDirs,
    masks: &Masks,
) -> Result<CredentialEnv, String> {
    let allowed = [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_FOUNDRY_RESOURCE",
        "ANTHROPIC_FOUNDRY_API_KEY",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_USE_VERTEX",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_REGION",
        "AZURE_RESOURCE_NAME",
        "AZURE_API_KEY",
        "AZURE_OPENAI_API_KEY",
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "ANTHROPIC_VERTEX_PROJECT_ID",
        "CLOUD_ML_REGION",
    ];
    let mut names = std::collections::HashSet::new();
    let mut env = Vec::with_capacity(credential.env.len() + credential.files.len());
    let mut secret_names = Vec::with_capacity(credential.env.len());
    for (name, value) in &credential.env {
        if !allowed.contains(&name.as_str()) || value.contains('\0') || !names.insert(name) {
            return Err("server returned invalid provider environment settings".into());
        }
        masks.add(value);
        env.push((name.clone(), value.clone()));
        secret_names.push(name.clone());
    }
    for file in &credential.files {
        if !allowed.contains(&file.env_name.as_str())
            || !names.insert(&file.env_name)
            || file.file_name.is_empty()
            || Path::new(&file.file_name).components().count() != 1
            || !matches!(
                Path::new(&file.file_name).components().next(),
                Some(std::path::Component::Normal(_))
            )
            || file.contents.contains('\0')
        {
            return Err("server returned an invalid provider credential file".into());
        }
        masks.add(&file.contents);
        let path = dirs.cfg.join(&file.file_name);
        crate::client::config::write_private(&path, file.contents.as_bytes())
            .map_err(|_| "cannot write the provider credential file".to_string())?;
        env.push((file.env_name.clone(), path.display().to_string()));
    }
    Ok((env, secret_names))
}

/// Runs `git` with `env`, its output into the log; its exit code.
async fn git_logged(args: &[&str], cwd: &Path, env: &[(String, String)], log: &Logger) -> i32 {
    let out = tokio::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .output()
        .await;
    match out {
        Ok(o) => {
            for l in String::from_utf8_lossy(&o.stdout)
                .lines()
                .chain(String::from_utf8_lossy(&o.stderr).lines())
            {
                log.node(l);
            }
            o.status.code().unwrap_or(-1)
        }
        Err(e) => {
            log.node(&format!("could not run git: {e}"));
            -1
        }
    }
}

async fn git_out(args: &[&str], cwd: &Path) -> Option<String> {
    let o = tokio::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// The branch and head the run left (plan §7.5 step 5): the newest worktree with commits
/// ahead of `origin/HEAD`, else the clone's own.
pub async fn branch_and_head(clone: &Path) -> (Option<String>, Option<String>) {
    let mut best: Option<(i64, Option<String>, String)> = None;
    if let Some(list) = git_out(&["worktree", "list", "--porcelain"], clone).await {
        for block in list.split("\n\n") {
            let path = block.lines().find_map(|l| l.strip_prefix("worktree "));
            let Some(path) = path.map(PathBuf::from) else {
                continue;
            };
            let branch = block
                .lines()
                .find_map(|l| l.strip_prefix("branch refs/heads/"))
                .map(str::to_string);
            let ahead = git_out(&["rev-list", "--count", "origin/HEAD..HEAD"], &path)
                .await
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
            if ahead == 0 {
                continue;
            }
            let (Some(head), Some(at)) = (
                git_out(&["rev-parse", "HEAD"], &path).await,
                git_out(&["log", "-1", "--format=%ct"], &path)
                    .await
                    .and_then(|t| t.parse::<i64>().ok()),
            ) else {
                continue;
            };
            if best.as_ref().is_none_or(|(t, _, _)| at > *t) {
                best = Some((at, branch, head));
            }
        }
    }
    if let Some((_, branch, head)) = best {
        return (branch, Some(head));
    }
    // No commits ahead of `origin/HEAD` it can see (no such ref, or none yet): the newest
    // worktree other than the clone, which is where the Axle flow works.
    if let Some(list) = git_out(&["worktree", "list", "--porcelain"], clone).await {
        let clone_real = std::fs::canonicalize(clone).ok();
        let mut newest: Option<(i64, Option<String>, String)> = None;
        for block in list.split("\n\n") {
            let Some(path) = block.lines().find_map(|l| l.strip_prefix("worktree ")) else {
                continue;
            };
            let path = PathBuf::from(path);
            if std::fs::canonicalize(&path).ok() == clone_real {
                continue;
            }
            let branch = block
                .lines()
                .find_map(|l| l.strip_prefix("branch refs/heads/"))
                .map(str::to_string);
            let (Some(head), Some(at)) = (
                git_out(&["rev-parse", "HEAD"], &path).await,
                git_out(&["log", "-1", "--format=%ct"], &path)
                    .await
                    .and_then(|t| t.parse::<i64>().ok()),
            ) else {
                continue;
            };
            if newest.as_ref().is_none_or(|(t, _, _)| at > *t) {
                newest = Some((at, branch, head));
            }
        }
        if let Some((_, branch, head)) = newest {
            return (branch, Some(head));
        }
    }
    (
        git_out(&["rev-parse", "--abbrev-ref", "HEAD"], clone)
            .await
            .filter(|b| b != "HEAD"),
        git_out(&["rev-parse", "HEAD"], clone).await,
    )
}

/// The Codex rollout file of `thread` under `$CODEX_HOME/sessions` (newest first).
fn codex_rollout(codex_home: &Path, thread: &str) -> Option<PathBuf> {
    fn walk(dir: &Path, thread: &str, depth: u32) -> Option<PathBuf> {
        let mut entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.file_name()));
        for e in entries {
            let p = e.path();
            if p.is_dir() && depth > 0 {
                if let Some(found) = walk(&p, thread, depth - 1) {
                    return Some(found);
                }
            } else if p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&format!("{thread}.jsonl")))
            {
                return Some(p);
            }
        }
        None
    }
    walk(&codex_home.join("sessions"), thread, 3)
}

/// Codex's hooks post no usage under `codex exec` (spike S10): send it as `SessionEnd` would.
async fn flush_codex_usage(
    home: &Path,
    claim: &ClaimedRun,
    account_env: &harness::AccountEnv,
    session: Option<crate::bridge::session_file::SessionInfo>,
    thread: Option<&str>,
    log: &Logger,
) {
    let (Some(info), Some(thread)) = (session, thread) else {
        log.node("no Codex session to report usage for");
        return;
    };
    let codex_home = harness::codex_home(home, &|k| harness::account_var(account_env, k));
    let Some(rollout) = codex_rollout(&codex_home, thread) else {
        log.node("no Codex rollout file to report usage from");
        return;
    };
    let stdin = serde_json::json!({
        "transcript_path": rollout.display().to_string(),
        "session_id": thread,
    })
    .to_string();
    let token = claim.token.clone();
    let account_env = account_env.clone();
    let env = move |k: &str| {
        if k == "AXL_TOKEN" {
            Some(token.clone())
        } else {
            harness::account_var(&account_env, k)
        }
    };
    let collect = crate::usage::collect::Collect {
        harness: crate::hook::Harness::Codex,
        home,
        stdin: &stdin,
        session: Some((info, std::time::SystemTime::now())),
        env: &env,
        session_end: true,
    };
    if let Some(line) = crate::usage::collect::collect(collect).await {
        log.node(&format!("usage: {line}"));
    }
}

/// Runs one run; the process exit code.
pub async fn exec_run(home: &Path, run: uuid::Uuid) -> i32 {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        eprintln!("axl node exec-run: could not read the claim on stdin");
        return 2;
    }
    let ExecInput { claim, node } = match serde_json::from_str(&input) {
        Ok(c) => c,
        Err(_) => {
            eprintln!("axl node exec-run: stdin is not a claimed run");
            return 2;
        }
    };
    drop(input);
    if claim.run != run {
        eprintln!(
            "axl node exec-run: stdin holds run {}, not {run}",
            claim.run
        );
        return 2;
    }
    let given = node.is_some();
    let cfg = match node.map_or_else(|| NodeConfig::load(home), Ok) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("axl node exec-run: {e}");
            return 2;
        }
    };
    // No daemon wrote the Codex fleet profile here (a container's fresh home): write it.
    if given && claim.harness == "codex" {
        let dir = harness::codex_home(home, &|k| std::env::var(k).ok());
        let written = self_exe().and_then(|axl| {
            std::fs::create_dir_all(&dir)?;
            crate::client::config::write_private(
                &harness::codex_profile_path(&dir),
                harness::codex_profile(&axl).as_bytes(),
            )
        });
        if let Err(e) = written {
            eprintln!("axl node exec-run: cannot write the Codex fleet profile: {e}");
        }
    }
    let api = NodeApi::new(&cfg.server_url);
    let masks = Masks::default();
    masks.add(&claim.token);
    let mut log = Logger::start(api.clone(), &claim, masks.clone());
    let report = execute(home, &cfg, &api, &claim, &masks, &mut log).await;
    let dirs = RunDirs::new(&cfg.work_root(home), claim.run);
    // A lost run has nothing to report.
    let mut code = 0;
    if let Some(mut report) = report {
        // The harness has ended; what is left is the report and the cleanup. The server ends
        // the run as soon as it takes the report, so the daemon's next heartbeat may be told
        // to stop it: that `SIGTERM` must not cut this executor off before its marks and
        // wipe (the daemon's `SIGKILL` after its grace still ends it).
        // SAFETY: plain signal call.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        log.close().await;
        report.log_tail = Some(log.tail(FINISH_TAIL_BYTES));
        let mut reported = false;
        for attempt in 0..FINAL_TRIES {
            match api
                .finish(claim.run, &claim.token, claim.epoch, &report)
                .await
            {
                Ok(()) | Err(ApiError::Lost) => {
                    reported = true;
                    break;
                }
                Err(e) => {
                    eprintln!("axl node exec-run: could not report the end of the run: {e}");
                    if attempt + 1 < FINAL_TRIES {
                        tokio::time::sleep(Duration::from_secs(2u64 << attempt)).await;
                    }
                }
            }
        }
        if report.auth_failed {
            let _ = std::fs::write(dirs.root.join(AUTH_FAILED_MARK), claim.harness.as_bytes());
        }
        // Unreported, the daemon ends the run itself (as an executor that crashed).
        if reported {
            let _ = std::fs::write(dirs.root.join(FINISHED_MARK), b"");
        } else {
            code = UNREPORTED;
        }
    } else {
        log.close().await;
    }
    masks.clear();
    for d in [&dirs.tmp, &dirs.cfg, &dirs.axle] {
        let _ = std::fs::remove_dir_all(d);
    }
    code
}

/// Everything up to `finish`; `None` when the run was lost (nothing to report).
async fn execute(
    home: &Path,
    cfg: &NodeConfig,
    api: &NodeApi,
    claim: &ClaimedRun,
    masks: &Masks,
    log: &mut Logger,
) -> Option<wire::FinishReport> {
    let fail = |error: String| {
        Some(wire::FinishReport {
            exit_code: -1,
            error: Some(error),
            ..wire::FinishReport::default()
        })
    };
    let dirs = RunDirs::new(&cfg.work_root(home), claim.run);
    for d in [&dirs.root, &dirs.tmp, &dirs.cfg] {
        if let Err(e) = make_private_dir(d) {
            return fail(format!("cannot create {}: {e}", d.display()));
        }
    }
    match api
        .phase(claim.run, &claim.token, claim.epoch, Some("cloning"))
        .await
    {
        Err(ApiError::Lost) => return None,
        Err(e) => log.node(&format!("could not report preparing: {e}")),
        Ok(()) => {}
    }
    let axl = match self_exe() {
        Ok(p) => p,
        Err(e) => return fail(format!("cannot find this axl: {e}")),
    };
    let github = match api.git_token(claim.run, &claim.token, claim.epoch).await {
        Ok(GitTokenReply::Token(t)) => {
            masks.add(&t.token);
            Some(t.token)
        }
        Ok(GitTokenReply::NoApp(why)) => {
            log.node(&format!("using this machine's GitHub credentials: {why}"));
            None
        }
        Err(ApiError::Lost) => return None,
        // Only an explicit `no_app` falls back to the machine's own credentials: an outage
        // must not switch a run to another GitHub identity.
        Err(e) => return fail(format!("could not get the run's GitHub token: {e}")),
    };
    let shim = match github {
        Some(_) => write_gh_shim(&dirs, &axl).unwrap_or_else(|e| {
            log.node(&format!("no gh shim: {e}"));
            None
        }),
        None => None,
    };
    let git_env = run_env(claim, cfg, &axl, github.as_deref(), shim.as_deref());

    // The clone, over HTTPS (the sandbox blocks SSH keys).
    let clone = dirs.clone.display().to_string();
    let mut args = vec!["clone", "--filter=blob:none"];
    if let Some(b) = claim.base_branch.as_deref() {
        args.extend(["--branch", b]);
    }
    args.extend([claim.repo_url.as_str(), clone.as_str()]);
    let code = git_logged(&args, &dirs.root, &git_env, log).await;
    if code != 0 {
        return fail(format!("git clone failed (exit {code})"));
    }

    let bundle = match api.bundle(claim.run, &claim.token, claim.epoch).await {
        Ok(Some(b)) => b,
        Ok(None) => {
            log.node("the server sends runs no instructions or skills (an older release)");
            wire::RunBundle::default()
        }
        Err(ApiError::Lost) => return None,
        Err(e) => {
            return fail(format!(
                "could not get the run's instructions and skills: {e}"
            ));
        }
    };
    for repo in &bundle.pending {
        log.node(&format!(
            "the skills of {repo} were still being read: this run starts without them (skill_get serves them once read)"
        ));
    }
    // Codex gets skills through `skill_get` only, and installs no plugins.
    let claude = claim.harness == "claude-code";
    let mut skills = false;
    if claude && !bundle.skills.is_empty() {
        match write_skills(&dirs.axle, &bundle.skills) {
            Ok(n) => {
                log.node(&format!("{n} skills for this run"));
                skills = n > 0;
            }
            Err(e) => return fail(format!("cannot write the run's skills: {e}")),
        }
    }
    let mut plugin_dirs = Vec::new();
    for p in bundle.plugins.iter().filter(|_| claude) {
        match install_plugin(cfg, &dirs, &git_env, p, log).await {
            Ok(dir) => plugin_dirs.push(dir),
            Err(why) => return fail(why),
        }
    }

    let launch_env = LaunchEnv {
        axl: &axl,
        server_url: &cfg.server_url,
        cargo_dirs: ["CARGO_HOME", "CARGO_TARGET_DIR"]
            .iter()
            .filter_map(|k| std::env::var_os(k).map(PathBuf::from))
            .chain(
                std::env::var_os("CARGO_HOME")
                    .is_none()
                    .then(|| home.join(".cargo")),
            )
            .collect(),
        instructions: Some(bundle.instructions).filter(|t| !t.trim().is_empty()),
        skills,
        plugin_dirs,
    };
    let launch = harness::launch(cfg, claim, &dirs, &launch_env);
    for (path, text) in &launch.files {
        if let Err(e) = crate::client::config::write_private(path, text.as_bytes()) {
            return fail(format!("cannot write {}: {e}", path.display()));
        }
    }
    let provider_env = match api
        .run_credential(claim.run, &claim.token, claim.epoch)
        .await
    {
        Ok(Some(credential)) => match prepare_provider_credential(&credential, &dirs, masks) {
            Ok(env) => Some(env),
            Err(why) => return fail(why),
        },
        Ok(None) => None,
        Err(ApiError::Lost) => return None,
        Err(e) => return fail(format!("could not get the run's provider credential: {e}")),
    };
    let vault_backed = provider_env.is_some();
    let mut harness_env = git_env;
    let secret_names = provider_env
        .as_ref()
        .map(|(_, names)| names.clone())
        .unwrap_or_default();
    if let Some((provider_env, _)) = provider_env {
        harness_env.extend(provider_env);
    }
    let (account_env, note) = match harness::run_account(
        home,
        cfg,
        &claim.harness,
        vault_backed,
        time::OffsetDateTime::now_utc(),
    ) {
        Ok(a) => a,
        Err(e) => return fail(e),
    };
    if let Some(note) = note {
        log.node(&note);
    }
    let account =
        harness::account_var(&account_env, crate::accounts::ACCOUNT_ENV).filter(|a| !a.is_empty());
    if let Some(name) = &account {
        log.node(&format!("on {} account {name}", claim.harness));
    }
    // The daemon writes the fleet profile into the normal Codex home only.
    if claim.harness == "codex" {
        let dir = harness::codex_home(home, &|k| harness::account_var(&account_env, k));
        if dir != harness::codex_home(home, &|k| std::env::var(k).ok()) {
            let written = crate::client::config::write_private(
                &harness::codex_profile_path(&dir),
                harness::codex_profile(&axl).as_bytes(),
            );
            if let Err(e) = written {
                return fail(format!("cannot write the Codex fleet profile: {e}"));
            }
        }
    }
    let mut command = tokio::process::Command::new(&launch.program);
    command
        .args(&launch.args)
        .current_dir(&dirs.clone)
        .env_remove(crate::session_mode::SESSION_ENV)
        .envs(harness_env.iter().map(|(k, v)| (k, v)));
    crate::accounts::apply(&mut command, &account_env);
    let spawned = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    if !secret_names.is_empty() {
        use secrecy::zeroize::Zeroize;
        for name in secret_names {
            for (_key, value) in harness_env.iter_mut().filter(|(key, _)| key == &name) {
                value.zeroize();
            }
        }
    }
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => return fail(format!("cannot start {}: {e}", launch.program)),
    };
    let pid = child.id().unwrap_or(0);
    log.node(&format!("started {} (pid {pid})", launch.program));
    let mut out = BufReader::new(child.stdout.take().expect("piped")).lines();
    let mut err = BufReader::new(child.stderr.take().expect("piped")).lines();
    let (mut out_done, mut err_done) = (false, false);
    let mut result: Option<(String, bool)> = None;
    let mut thread: Option<String> = None;
    let mut session = None;
    let mut lost = log.lost.clone();
    let mut lost_closed = false;
    let mut lost_at: Option<Instant> = None;
    let mut grace = tokio::time::interval(Duration::from_secs(1));
    let mut look = tokio::time::interval(Duration::from_secs(2));
    let mut status = None;
    let mut exited_at: Option<Instant> = None;
    let mut drain = tokio::time::interval(Duration::from_millis(200));
    loop {
        if status.is_some() && out_done && err_done {
            break;
        }
        tokio::select! {
            line = out.next_line(), if !out_done => match line {
                Ok(Some(l)) => {
                    if let Some(r) = harness::claude_result(&l) {
                        result = Some(r);
                    }
                    if thread.is_none() {
                        thread = harness::codex_thread(&l);
                    }
                    log.line("stdout", &l);
                }
                _ => out_done = true,
            },
            line = err.next_line(), if !err_done => match line {
                Ok(Some(l)) => log.line("stderr", &l),
                _ => err_done = true,
            },
            changed = lost.changed(), if !lost_closed => {
                if changed.is_err() {
                    lost_closed = true;
                } else if *lost.borrow() {
                    lost_closed = true;
                    log.node("the server says this run is no longer live; stopping it");
                    // The whole group, as a cancel would: this executor stays to reap it.
                    // SAFETY: plain signal calls; SIGTERM is ignored here only.
                    unsafe {
                        libc::signal(libc::SIGTERM, libc::SIG_IGN);
                        libc::kill(-libc::getpgrp(), libc::SIGTERM);
                    }
                    lost_at = Some(Instant::now());
                }
            }
            // A `select!` condition is read once per pass: test the time inside the branch,
            // or a pass with nothing else to wake it never ends.
            _ = grace.tick(), if lost_at.is_some() => {
                if lost_at.is_some_and(|t| t.elapsed() >= KILL_GRACE) {
                    // SAFETY: as above; this ends the executor too, which has nothing to report.
                    unsafe { libc::kill(-libc::getpgrp(), libc::SIGKILL) };
                }
            }
            _ = look.tick(), if session.is_none() && claim.harness == "codex" => {
                session = std::fs::read(crate::bridge::session_file::path(home, pid))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok());
            }
            s = child.wait(), if status.is_none() => {
                status = Some(s);
                exited_at = Some(Instant::now());
            }
            _ = drain.tick(), if exited_at.is_some() => {
                if exited_at.is_some_and(|t| t.elapsed() >= DRAIN_GRACE) {
                    log.node("output still open after the harness exited; not waiting for it");
                    break;
                }
            }
        }
    }
    if *log.lost.borrow() {
        return None;
    }
    let exit_code = match status {
        Some(Ok(s)) => s.code().unwrap_or(-1),
        _ => -1,
    };
    log.node(&format!("{} exited with {exit_code}", launch.program));
    if claim.harness == "codex" {
        flush_codex_usage(home, claim, &account_env, session, thread.as_deref(), log).await;
    }
    let (branch, head_sha) = branch_and_head(&dirs.clone).await;
    let summary = if claim.harness == "codex" {
        std::fs::read_to_string(dirs.tmp.join("last.txt"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        result.as_ref().map(|(text, _)| text.clone())
    };
    // Re-probe first (exit 1 means signed out); the patterns catch a login that only looks
    // valid locally (plan §9.5). A vault-backed run needs no local login, so only the
    // patterns count for it.
    let auth_failed = exit_code != 0
        && ((!vault_backed
            && !harness::signed_in(&claim.harness, &cfg.bin(&claim.harness), &account_env).await)
            || wire::auth_failed_in(&claim.harness, &log.tail(TAIL_BYTES)));
    let error = if auth_failed && vault_backed {
        Some(format!(
            "{} rejected the vault credential bound to it: update the credential and retry",
            claim.harness
        ))
    } else if auth_failed {
        let on = account
            .map(|a| format!(" (account {a})"))
            .unwrap_or_default();
        Some(format!(
            "{} is signed out on {}{on}: sign in there and retry",
            claim.harness, cfg.name
        ))
    } else if exit_code != 0 {
        Some(format!("{} exited with {exit_code}", launch.program))
    } else {
        result
            .filter(|(_, is_error)| *is_error)
            .map(|(text, _)| text)
    };
    // The harness's own words can quote a secret: mask them as the log is.
    Some(wire::FinishReport {
        exit_code,
        summary: summary.map(|s| masks.apply(&s)),
        branch,
        head_sha,
        error: error.map(|e| masks.apply(&e)),
        log_tail: None,
        auth_failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_on_char_boundaries_and_masks() {
        assert_eq!(cut("héllo", 2), "h");
        assert_eq!(tail_of("héllo", 4), "llo");
        let m = Masks::default();
        m.add("axl_secret_token");
        m.add("short");
        assert_eq!(m.apply("t=axl_secret_token short"), "t=<redacted> short");
        assert_eq!(sh_quote("/a b/it's"), "'/a b/it'\\''s'");
    }

    #[test]
    fn masks_each_line_and_the_json_escaped_form_of_a_multiline_secret() {
        let m = Masks::default();
        m.add("-----BEGIN KEY-----\nline-one-secret\nline-two-secret\n-----END KEY-----");
        assert_eq!(m.apply("got line-one-secret"), "got <redacted>");
        assert_eq!(m.apply("  line-two-secret  "), "  <redacted>  ");
        // Claude's stream JSON escapes newlines inside a tool result.
        let json = serde_json::to_string(
            "x -----BEGIN KEY-----\nline-one-secret\nline-two-secret\n-----END KEY----- y",
        )
        .unwrap();
        let masked = m.apply(&json);
        assert!(!masked.contains("line-one-secret") && !masked.contains("line-two-secret"));
    }

    #[test]
    fn masks_the_private_key_of_a_service_account_file_however_it_is_printed() {
        let file = "{\n  \"type\": \"service_account\",\n  \"private_key\": \"-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\\nkqhkiG9w0BAQEFAASCBKcwggSjAgEAAo\\n-----END PRIVATE KEY-----\\n\"\n}\n";
        let m = Masks::default();
        m.add(file);
        let secrets = [
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC",
            "kqhkiG9w0BAQEFAASCBKcwggSjAgEAAo",
        ];
        // The file as cat prints it, line by line.
        for line in file.lines() {
            let masked = m.apply(line);
            assert!(secrets.iter().all(|s| !masked.contains(s)), "{masked}");
        }
        // The file inside a JSON string (a tool result in stream JSON), and the parsed key.
        let key: serde_json::Value = serde_json::from_str(file).unwrap();
        let key = key["private_key"].as_str().unwrap();
        for text in [serde_json::to_string(file).unwrap(), key.to_string()] {
            for line in text.lines() {
                let masked = m.apply(line);
                assert!(secrets.iter().all(|s| !masked.contains(s)), "{masked}");
            }
        }
    }

    #[test]
    fn accepts_azure_foundry_credential_environment() {
        let root = tempfile::tempdir().unwrap();
        let dirs = RunDirs::new(root.path(), uuid::Uuid::new_v4());
        let masks = Masks::default();
        let credential = wire::RunCredential {
            provider: "azure".into(),
            env: vec![
                ("CLAUDE_CODE_USE_FOUNDRY".into(), "1".into()),
                ("ANTHROPIC_FOUNDRY_RESOURCE".into(), "acme-foundry".into()),
                (
                    "ANTHROPIC_FOUNDRY_API_KEY".into(),
                    "foundry-secret-token".into(),
                ),
            ],
            files: Vec::new(),
        };

        let (env, secret_names) = prepare_provider_credential(&credential, &dirs, &masks).unwrap();
        assert_eq!(env, credential.env);
        assert_eq!(
            secret_names,
            [
                "CLAUDE_CODE_USE_FOUNDRY",
                "ANTHROPIC_FOUNDRY_RESOURCE",
                "ANTHROPIC_FOUNDRY_API_KEY",
            ]
        );
        assert_eq!(masks.apply("api=foundry-secret-token"), "api=<redacted>");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_upload_drops_output_instead_of_queueing_it() {
        // A server that takes the connection and never answers: the first flush hangs.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let claim = ClaimedRun {
            run: uuid::Uuid::now_v7(),
            epoch: 1,
            token: "t".into(),
            expires_at: time::OffsetDateTime::now_utc(),
            task: uuid::Uuid::now_v7(),
            short: "axl-00000000".into(),
            project_key: "p".into(),
            repo_url: "r".into(),
            base_branch: None,
            harness: "claude-code".into(),
            purpose: "work".into(),
            slot: 1,
            prompt: String::new(),
        };
        let log = Logger::start(NodeApi::new(&url), &claim, Masks::default());
        let line = "x".repeat(1000);
        // Past `BATCH_BYTES`: the uploader starts its (hanging) flush.
        for _ in 0..40 {
            log.line("stdout", &line);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = Instant::now();
        let extra = LOG_QUEUE + 500;
        for _ in 0..extra {
            log.line("stdout", &line);
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        let dropped = log.dropped.load(std::sync::atomic::Ordering::Relaxed);
        assert!(dropped >= 500 * line.len(), "{dropped}");
        assert!(dropped <= extra * line.len(), "{dropped}");
        let note = dropped_marker(&log.dropped).unwrap();
        assert_eq!(
            note,
            format!("{dropped} bytes of output dropped: the upload fell behind")
        );
        assert_eq!(dropped_marker(&log.dropped), None);
    }

    #[tokio::test]
    async fn the_branch_is_the_run_worktree_s_not_the_clone_s() {
        let root = std::env::temp_dir().join(format!("axl-node-br-{}", uuid::Uuid::now_v7()));
        let clone = root.join("clone");
        std::fs::create_dir_all(&clone).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(dir)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&clone, &["init", "-q", "-b", "main"]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let (branch, _) = branch_and_head(&clone).await;
        assert_eq!(branch.as_deref(), Some("main"));
        git(
            &clone,
            &["worktree", "add", "-q", "-b", "axl-12345678", "../wt"],
        );
        git(
            &root.join("wt"),
            &["commit", "-q", "--allow-empty", "-m", "work"],
        );
        let (branch, head) = branch_and_head(&clone).await;
        assert_eq!(branch.as_deref(), Some("axl-12345678"));
        let want = git_out(&["rev-parse", "HEAD"], &root.join("wt")).await;
        assert_eq!(head, want);
        let _ = std::fs::remove_dir_all(&root);
    }
}
