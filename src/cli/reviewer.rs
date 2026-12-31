//! `axl reviewer`: the local review worker for `/v1/review-jobs` (docs/cli.md#axl-reviewer).
//!
//! A loop: claim a job with this machine's agent token, check its head out in a temporary
//! detached worktree of the local checkout of its repository, run the reviewer there
//! (`codex review --base <base_sha>`, or Claude on the diff), renew the lease while it runs,
//! post the findings as a receipt and remove the worktree. It never pushes, and it leaves the
//! checkout's working tree and branches alone: the worktree is detached, runs no hooks, and is
//! removed after each job, also when the worker is stopped mid-review.
//!
//! The claim asks only for jobs of its `--reviewer` and none it already tried. A job it will
//! not run (no checkout of its repository here) goes straight back to the queue; one whose
//! review failed or timed out gets no receipt, and its lease lapses. Either way another
//! worker can take it, and this worker does not try the same job again.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::client::{Api, AxlDir, ReviewJob, read_token, resolve_server_url_with_warning};
use crate::domain::Severity;
use crate::shared::links::{RepoRef, repo_of_key};
use crate::shared::review::{Finding, Reviewer};

/// How long one review may run.
pub const REVIEW_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How often a running review's lease is renewed (the server leases for 10 minutes).
pub const RENEW_EVERY: Duration = Duration::from_secs(3 * 60);
/// The first and the longest wait between claims when there is no job.
const IDLE_MIN: Duration = Duration::from_secs(15);
const IDLE_MAX: Duration = Duration::from_secs(5 * 60);
/// The most reviewer output kept (its end, where the review is).
const OUTPUT_KEEP: usize = 512 * 1024;
/// The largest diff Claude is given.
const MAX_DIFF_BYTES: usize = 400 * 1024;
/// How long one git command may take (a fetch included).
const GIT_TIMEOUT: Duration = Duration::from_secs(300);
/// The server's limits on a receipt (`service::review_jobs`).
const MAX_FINDINGS: usize = 200;
const MAX_TITLE: usize = 300;
const MAX_BODY: usize = 8_000;
const MAX_TEXT: usize = 200;
/// The most jobs the worker keeps out of its claims; past it the oldest go first.
const TRIED_CAP: usize = 256;

/// Drops tried jobs older than the server's age limit (it fails them by then) and, past
/// `TRIED_CAP`, the oldest, so the skip list a long-running worker sends stays small.
fn prune_tried(tried: &mut HashMap<Uuid, Instant>, now: Instant) {
    let max_age = crate::shared::review::REVIEW_JOB_MAX_AGE.unsigned_abs();
    tried.retain(|_, at| now.duration_since(*at) < max_age);
    if tried.len() > TRIED_CAP {
        let mut by_age: Vec<(Uuid, Instant)> = tried.iter().map(|(id, at)| (*id, *at)).collect();
        by_age.sort_by_key(|(_, at)| *at);
        for (id, _) in &by_age[..by_age.len() - TRIED_CAP] {
            tried.remove(id);
        }
    }
}

/// The claim's skip list and cursor. Once the list is full, the claim also asks only for jobs
/// after `last` (the latest one claimed here), so a worker with more unrunnable jobs than
/// `TRIED_CAP` keeps moving through the queue instead of cycling back to the evicted ones.
fn claim_args(
    tried: &mut HashMap<Uuid, Instant>,
    last: Option<Uuid>,
    now: Instant,
) -> (Vec<Uuid>, Option<Uuid>) {
    prune_tried(tried, now);
    let after = last.filter(|_| tried.len() >= TRIED_CAP);
    (tried.keys().copied().collect(), after)
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct ReviewerArgs {
    /// Take at most one job, then exit (0 when there was none or its receipt was posted)
    #[arg(long)]
    pub once: bool,
    /// A local checkout to look for a job's repository in, before the current directory and
    /// the repositories `axl scope bind` bound; repeat for several
    #[arg(long = "repo", value_name = "PATH")]
    pub repos: Vec<PathBuf>,
    /// Review only the jobs that ask for this reviewer (codex or claude); leave the others to
    /// another worker
    #[arg(long, value_parser = parse_reviewer)]
    pub reviewer: Option<Reviewer>,
}

fn parse_name(r: Reviewer) -> &'static str {
    match r {
        Reviewer::Codex => "codex",
        Reviewer::Claude => "claude",
    }
}

fn parse_reviewer(s: &str) -> Result<Reviewer, String> {
    match s {
        "codex" => Ok(Reviewer::Codex),
        "claude" => Ok(Reviewer::Claude),
        _ => Err("expected codex or claude".into()),
    }
}

/// What the worker reads from the process; tests set their own.
#[derive(Debug, Clone)]
pub struct ReviewerEnv {
    pub home: PathBuf,
    /// `AXL_SERVER_URL`, `AXL_TOKEN`.
    pub server_url: Option<String>,
    pub token: Option<String>,
    /// This machine's name, sent in each receipt.
    pub host: String,
    /// The `codex` and `claude` programs.
    pub codex: PathBuf,
    pub claude: PathBuf,
    /// Where the temporary worktrees go.
    pub scratch: PathBuf,
    /// The current directory: a checkout to look in after `--repo`.
    pub cwd: Option<PathBuf>,
    pub review_timeout: Duration,
    pub renew_every: Duration,
}

impl ReviewerEnv {
    pub fn from_process(home: PathBuf) -> Self {
        Self {
            home,
            server_url: std::env::var("AXL_SERVER_URL").ok(),
            token: std::env::var("AXL_TOKEN").ok(),
            host: crate::client::host_from_process(),
            codex: "codex".into(),
            claude: "claude".into(),
            scratch: std::env::temp_dir(),
            cwd: std::env::current_dir().ok(),
            review_timeout: REVIEW_TIMEOUT,
            renew_every: RENEW_EVERY,
        }
    }
}

/// What one turn of the loop did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    NoJob,
    Posted,
    /// A job it did not review, or a review or receipt that failed.
    NotPosted,
    /// The claim itself failed.
    Unreachable,
}

/// Runs the worker; the exit code. Without `--once` it runs until stopped.
pub async fn run(args: &ReviewerArgs, env: &ReviewerEnv) -> u8 {
    let dir = AxlDir::new(&env.home);
    let (url, warning) = resolve_server_url_with_warning(env.server_url.as_deref(), &dir);
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    let token = match read_token(env.token.as_deref(), &dir) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("axl reviewer: {e}");
            return 1;
        }
    };
    let api = Api::for_target(&dir, &url);
    if !args.once {
        eprintln!("axl reviewer: taking review jobs from {url}");
    }
    let mut tried: HashMap<Uuid, Instant> = HashMap::new();
    let mut last: Option<Uuid> = None;
    let mut idle = IDLE_MIN;
    loop {
        let turn = tokio::select! {
            t = turn(&api, &token, args, env, &mut tried, &mut last) => t,
            () = stopped() => {
                eprintln!("axl reviewer: stopped");
                return 0;
            }
        };
        if args.once {
            return u8::from(!matches!(turn, Turn::NoJob | Turn::Posted));
        }
        // Straight on after a receipt; a failed review backs off like an empty queue.
        if turn != Turn::Posted {
            tokio::select! {
                () = tokio::time::sleep(idle) => {}
                () = stopped() => return 0,
            }
            idle = (idle * 2).min(IDLE_MAX);
        } else {
            idle = IDLE_MIN;
        }
    }
}

/// SIGINT or SIGTERM (a service stop).
async fn stopped() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

async fn turn(
    api: &Api,
    token: &str,
    args: &ReviewerArgs,
    env: &ReviewerEnv,
    tried: &mut HashMap<Uuid, Instant>,
    last: &mut Option<Uuid>,
) -> Turn {
    // The jobs tried here stay out of the claim, so one this worker cannot run does not
    // come back to it ahead of the rest of the queue.
    let (skip, after) = claim_args(tried, *last, Instant::now());
    let job = match api
        .review_job_claim(token, args.reviewer.map(parse_name), &skip, after)
        .await
    {
        Ok(Some(job)) => job,
        Ok(None) => {
            // The end of the queue: the next pass starts from its head again.
            if after.is_some() {
                *last = None;
            }
            return Turn::NoJob;
        }
        Err(e) => {
            eprintln!("axl reviewer: could not claim a job: {e}");
            return Turn::Unreachable;
        }
    };
    *last = Some(job.id);
    let what = format!(
        "{}#{} at {}",
        job.repo,
        job.number,
        &job.head_sha[..job.head_sha.len().min(12)]
    );
    // Only from a server older than `skip`: it failed here once; leave it to another worker.
    if tried.insert(job.id, Instant::now()).is_some() {
        eprintln!(
            "axl reviewer: {what}: already tried here; {}",
            release(api, token, &job).await
        );
        return Turn::NotPosted;
    }
    let (reviewer, checkout) = match runnable(&job, args, env) {
        Ok(found) => found,
        Err(why) => {
            eprintln!(
                "axl reviewer: {what}: not reviewed here: {why}; {}",
                release(api, token, &job).await
            );
            return Turn::NotPosted;
        }
    };
    match review(api, token, &job, reviewer, &checkout, env).await {
        Ok(outcome) => {
            let clean = outcome.get("clean").and_then(Value::as_bool) == Some(true);
            let blocking = outcome.get("blocking").and_then(Value::as_u64).unwrap_or(0);
            eprintln!(
                "axl reviewer: {what}: receipt posted ({})",
                if clean {
                    "clean".to_string()
                } else {
                    format!("{blocking} blocking finding(s)")
                }
            );
            Turn::Posted
        }
        // Not released: the attempt counts, so a job that fails every reviewer runs out.
        Err(why) => {
            eprintln!(
                "axl reviewer: {what}: no receipt: {why}; the lease lapses and another worker \
                 can take the job"
            );
            Turn::NotPosted
        }
    }
}

/// Hands a job this worker will not run back to the queue; the log line's end.
async fn release(api: &Api, token: &str, job: &ReviewJob) -> &'static str {
    match api.review_job_release(token, job.id, job.lease_token).await {
        Ok(true) => "returned it to the queue",
        Ok(false) => "its lease was already lost",
        Err(e) => {
            eprintln!("axl reviewer: releasing the job failed: {e}");
            "the lease lapses and another worker can take the job"
        }
    }
}

/// Whether this worker can review `job`: its reviewer and the local checkout of its
/// repository, or why not.
fn runnable(
    job: &ReviewJob,
    args: &ReviewerArgs,
    env: &ReviewerEnv,
) -> Result<(Reviewer, PathBuf), String> {
    let want = RepoRef::parse(&job.repo).ok_or("the job names no owner/name repository")?;
    for sha in [&job.head_sha, &job.base_sha] {
        if !is_sha(sha) {
            return Err(format!("{sha:?} is not a commit id"));
        }
    }
    let reviewer = match job.reviewer.as_str() {
        "claude" => Reviewer::Claude,
        _ => Reviewer::Codex,
    };
    // The receipt is stored under the job's reviewer, so running another one would be
    // recorded as the wrong kind. The claim filters by reviewer; a server older than that
    // filter can still hand one over.
    if let Some(only) = args.reviewer
        && only != reviewer
    {
        return Err(format!(
            "this worker runs only {}, and the job asks for {}",
            parse_name(only),
            job.reviewer
        ));
    }
    let mut candidates = args.repos.clone();
    candidates.extend(env.cwd.clone());
    if let Ok(bound) = crate::client::load_local_projects(&AxlDir::new(&env.home)) {
        candidates.extend(bound.repos.keys().map(PathBuf::from));
    }
    let checkout = candidates
        .into_iter()
        .find(|p| origin_repo(p).as_ref() == Some(&want))
        .ok_or_else(|| {
            format!(
                "no checkout of {want} on this machine (pass --repo <path>, or bind it with \
                 `axl scope bind`)"
            )
        })?;
    Ok((reviewer, checkout))
}

/// Reviews `job` in a worktree of `checkout` and posts its receipt; the server's outcome,
/// or why not.
async fn review(
    api: &Api,
    token: &str,
    job: &ReviewJob,
    reviewer: Reviewer,
    checkout: &Path,
    env: &ReviewerEnv,
) -> Result<Value, String> {
    let tree = Worktree::add(
        checkout,
        // Per process too: another worker that took this job over after a lapsed lease must
        // never remove this one's worktree.
        &env.scratch
            .join(format!("axl-review-{}-{}", job.id, std::process::id())),
        job,
    )
    .await?;
    let lease = async {
        loop {
            tokio::time::sleep(env.renew_every).await;
            match api.review_job_renew(token, job.id, job.lease_token).await {
                Ok(true) => {}
                Ok(false) => return "the lease was lost (the PR moved on or the job ended)",
                // A blip: the next renewal, or the receipt, finds out whether it held.
                Err(e) => eprintln!("axl reviewer: renewing the lease failed: {e}"),
            }
        }
    };
    let ran = tokio::select! {
        r = run_reviewer(reviewer, &tree.path, job, env) => r,
        why = lease => Err(why.to_string()),
    };
    drop(tree);
    let (version, findings) = ran?;
    let receipt = json!({
        "lease_token": job.lease_token,
        "reviewer_version": cut(&version, MAX_TEXT),
        "host": cut(&env.host, MAX_TEXT),
        "findings": findings,
    });
    api.review_job_receipt(token, job.id, &receipt)
        .await
        .map_err(|e| format!("posting the receipt failed: {e}"))
}

fn is_sha(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The `owner/name` of the checkout at `dir`'s `origin`.
fn origin_repo(dir: &Path) -> Option<RepoRef> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["config", "--get", "remote.origin.url"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let url = String::from_utf8_lossy(&out.stdout);
    repo_of_key(&crate::bridge::project::normalize_origin(url.trim())?)
}

/// Runs git in `dir`; its stdout, or why not.
async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let run = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(GIT_TIMEOUT, run)
        .await
        .map_err(|_| format!("git {} timed out", args[0]))?
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// A detached worktree of the job's head, removed on drop (also when the worker is stopped
/// mid-review).
struct Worktree {
    checkout: PathBuf,
    path: PathBuf,
}

impl Worktree {
    async fn add(checkout: &Path, path: &Path, job: &ReviewJob) -> Result<Self, String> {
        // A leftover of a worker that was killed.
        drop(Self {
            checkout: checkout.to_path_buf(),
            path: path.to_path_buf(),
        });
        let has = |sha: &str| {
            let spec = format!("{sha}^{{commit}}");
            async move { git(checkout, &["cat-file", "-e", &spec]).await.is_ok() }
        };
        if !has(&job.head_sha).await || !has(&job.base_sha).await {
            git(
                checkout,
                &[
                    "fetch",
                    "--no-tags",
                    "--quiet",
                    "origin",
                    &job.head_sha,
                    &job.base_sha,
                ],
            )
            .await?;
        }
        // The guard exists before `worktree add` runs, so a stop (or a failure) while it runs
        // still removes whatever it registered.
        let tree = Self {
            checkout: checkout.to_path_buf(),
            path: path.to_path_buf(),
        };
        let path_arg = path.to_string_lossy();
        // No hooks: the head is someone else's code, and a hooks path inside it would run.
        git(
            checkout,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "--detach",
                "--quiet",
                &path_arg,
                &job.head_sha,
            ],
        )
        .await?;
        Ok(tree)
    }
}

impl Drop for Worktree {
    fn drop(&mut self) {
        let git = |args: &[&std::ffi::OsStr]| {
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.checkout)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        };
        git(&[
            "worktree".as_ref(),
            "remove".as_ref(),
            "--force".as_ref(),
            self.path.as_os_str(),
        ]);
        let _ = std::fs::remove_dir_all(&self.path);
        git(&["worktree".as_ref(), "prune".as_ref()]);
    }
}

/// Kills a reviewer's process group when dropped (a timeout, a lost lease, a stop).
struct Group(Option<i32>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: kill(2) with a negative pid signals that process group and nothing else.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

/// Runs `reviewer` in `root` on the job's change; its version and findings, or why not.
async fn run_reviewer(
    reviewer: Reviewer,
    root: &Path,
    job: &ReviewJob,
    env: &ReviewerEnv,
) -> Result<(String, Vec<Finding>), String> {
    let (bin, name) = match reviewer {
        Reviewer::Codex => (&env.codex, "codex"),
        Reviewer::Claude => (&env.claude, "claude"),
    };
    let mut cmd = tokio::process::Command::new(bin);
    let input = match reviewer {
        Reviewer::Codex => {
            cmd.args(["review", "--base", &job.base_sha]);
            None
        }
        Reviewer::Claude => {
            let range = format!("{}...HEAD", job.base_sha);
            let diff = git(root, &["diff", &range]).await?;
            if diff.len() > MAX_DIFF_BYTES {
                return Err(format!(
                    "the diff is {} KiB, over the {} KiB a Claude review takes",
                    diff.len().div_ceil(1024),
                    MAX_DIFF_BYTES / 1024
                ));
            }
            // No tools and no MCP servers: the diff is untrusted text, as in `axl check`.
            cmd.args(["-p", "--tools", "", "--strict-mcp-config"]);
            Some(claude_prompt(&diff))
        }
    };
    let version = version(bin, name).await;
    let mut child = cmd
        .current_dir(root)
        // The reviewer is not an Axle agent: no session, no hooks talking to the server.
        .env("AXL_SESSION", "off")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("{name} is not installed"),
            _ => format!("could not start {name}: {e}"),
        })?;
    let mut group = Group(child.id().and_then(|p| i32::try_from(p).ok()));
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().ok_or("no reviewer stdout")?;
    let work = async {
        let write = async {
            if let (Some(mut stdin), Some(text)) = (stdin, input) {
                let _ = stdin.write_all(text.as_bytes()).await;
            }
        };
        let read = async {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            while let Ok(n) = stdout.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 2 * OUTPUT_KEEP {
                    buf.drain(..buf.len() - OUTPUT_KEEP);
                }
            }
            buf
        };
        let ((), buf) = tokio::join!(write, read);
        (child.wait().await, buf)
    };
    let (status, buf) = tokio::time::timeout(env.review_timeout, work)
        .await
        .map_err(|_| {
            format!(
                "{name} timed out after {} min",
                env.review_timeout.as_secs() / 60
            )
        })?;
    group.0 = None;
    match status {
        Ok(s) if s.success() => {
            let roots = [root.to_path_buf(), root.canonicalize().unwrap_or_default()];
            let text = String::from_utf8_lossy(&buf);
            let findings = match reviewer {
                Reviewer::Codex => parse_codex(&text, &roots),
                Reviewer::Claude => parse_claude(&text, &roots),
            };
            Ok((version, findings.map_err(|why| format!("{name}: {why}"))?))
        }
        Ok(s) => Err(match s.code() {
            Some(c) => format!("{name} exited {c}"),
            None => format!("{name} was killed"),
        }),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// `<bin> --version`'s first line, or the reviewer's name.
async fn version(bin: &Path, name: &str) -> String {
    let run = tokio::process::Command::new(bin)
        .arg("--version")
        .env("AXL_SESSION", "off")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let line = match tokio::time::timeout(Duration::from_secs(20), run).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string(),
        _ => String::new(),
    };
    if line.is_empty() {
        name.to_string()
    } else if line.to_ascii_lowercase().contains(name) {
        line
    } else {
        format!("{name} {line}")
    }
}

fn claude_prompt(diff: &str) -> String {
    format!(
        "You review a pull request. Find the real problems the change below introduces: bugs, \
         security holes, data loss, broken contracts, missing error handling that matters. \
         Skip style nits and problems the change did not introduce. Use only the diff; do not \
         run commands or edit files.\n\nReply with one JSON object and nothing else:\n\
         {{\"findings\": [{{\"severity\": \"P1\", \"title\": \"<short title>\", \"body\": \
         \"<one paragraph: what goes wrong, when, and what to do>\", \"path\": \"<path>\", \
         \"line\": <line>}}]}}\n\nseverity is P0 (breaks production or loses data), P1 (a \
         serious bug), P2 (a real bug in a less common case) or P3 (minor). path is relative \
         to the repository root and line is a line on the new side of the diff. With nothing \
         to report, reply exactly: {{\"findings\": []}}\n\nDiff:\n{diff}\n"
    )
}

/// Phrases Codex ends a review with when it has nothing to report.
const CODEX_CLEAN: &[&str] = &[
    "no actionable",
    "no findings",
    "no issues",
    "found no ",
    "no bugs",
    "no defects",
    "did not find any",
];

/// A Codex review reply: its findings, or none when it says so plainly. Fails closed: a
/// reply with no finding that parses and no clean phrase, or one that names findings
/// (`[P`, "Review comment") none of which parse, is not a review, so it gets no receipt.
pub fn parse_codex(text: &str, roots: &[PathBuf]) -> Result<Vec<Finding>, String> {
    let found = parse_findings(text, roots);
    if !found.is_empty() {
        return Ok(found);
    }
    let lower = text.to_lowercase();
    let names_findings = text.contains("[P") || lower.contains("review comment");
    if !names_findings && CODEX_CLEAN.iter().any(|p| lower.contains(p)) {
        return Ok(Vec::new());
    }
    Err(unrecognised(text))
}

/// A Claude reply: the JSON object [`claude_prompt`] asks for (a code fence or words around
/// it are tolerated). Anything else is not a review.
pub fn parse_claude(text: &str, roots: &[PathBuf]) -> Result<Vec<Finding>, String> {
    #[derive(serde::Deserialize)]
    struct Reply {
        findings: Vec<Item>,
    }
    #[derive(serde::Deserialize)]
    struct Item {
        severity: Severity,
        title: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        line: Option<u32>,
    }
    let json = match (text.find('{'), text.rfind('}')) {
        (Some(a), Some(b)) if a < b => &text[a..=b],
        _ => return Err(unrecognised(text)),
    };
    let reply: Reply = serde_json::from_str(json).map_err(|_| unrecognised(text))?;
    let mut out: Vec<Finding> = Vec::new();
    for i in reply.findings {
        let path = i.path.as_deref().and_then(|p| relative(p, roots));
        let title = cut(&i.title, MAX_TITLE);
        let f = Finding {
            severity: i.severity,
            title: if title.is_empty() {
                "Finding".into()
            } else {
                title
            },
            body: cut(&i.body, MAX_BODY),
            line: path.as_ref().and(i.line.filter(|n| *n > 0)),
            path,
        };
        if !out.contains(&f) {
            out.push(f);
        }
    }
    out.sort_by_key(|f| f.severity);
    out.truncate(MAX_FINDINGS);
    Ok(out)
}

/// Why a reply was refused, with its first lines for the log.
fn unrecognised(text: &str) -> String {
    let head: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(5)
        .collect();
    if head.is_empty() {
        "the reply was empty, with no clean verdict".into()
    } else {
        format!(
            "the reply is neither findings nor a clean verdict Axle recognises; it began: {}",
            cut(&head.join(" | "), 400)
        )
    }
}

fn cut(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

/// Parses a reviewer's reply into findings: each line `[P<n>] <title> — <path>:<line>`
/// (a list bullet, bold markers and the location are optional; a ` - ` works for the dash)
/// starts one, and the indented lines after it are its body. A path under one of `roots`
/// (the worktree) is made relative; one that is still absolute, or leaves the repository,
/// is dropped with its line. Exact repeats (Codex prints its final message twice in some
/// modes) count once; the most severe 200 are kept.
pub fn parse_findings(text: &str, roots: &[PathBuf]) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    let mut current: Option<Finding> = None;
    let finish = |f: Option<Finding>, out: &mut Vec<Finding>| {
        if let Some(mut f) = f {
            f.body = cut(&f.body, MAX_BODY);
            if !out.contains(&f) {
                out.push(f);
            }
        }
    };
    for line in text.lines() {
        if let Some((severity, rest)) = badge(line) {
            finish(current.take(), &mut out);
            let (title, path, line_no) = split_location(rest, roots);
            let title = cut(
                title.trim_matches(|c: char| c == '*' || c.is_whitespace()),
                MAX_TITLE,
            );
            current = Some(Finding {
                severity,
                title: if title.is_empty() {
                    "Finding".into()
                } else {
                    title
                },
                body: String::new(),
                path,
                line: line_no,
            });
        } else if let Some(f) = current.as_mut() {
            if line.trim().is_empty() {
                if !f.body.is_empty() {
                    f.body.push('\n');
                }
            } else if line.starts_with([' ', '\t']) {
                if !f.body.is_empty() && !f.body.ends_with('\n') {
                    f.body.push(' ');
                }
                f.body.push_str(line.trim());
            } else {
                // Unindented text after a finding (Codex's summary) ends it.
                finish(current.take(), &mut out);
            }
        }
    }
    finish(current, &mut out);
    out.sort_by_key(|f| f.severity);
    out.truncate(MAX_FINDINGS);
    out
}

/// The severity and the rest of a line that starts a finding.
fn badge(line: &str) -> Option<(Severity, &str)> {
    let t = line
        .trim_start()
        .trim_start_matches(['-', '*', '•'])
        .trim_start()
        .trim_start_matches("**");
    let rest = t.strip_prefix("[P")?;
    let severity = match rest.as_bytes().first()? {
        b'0' => Severity::P0,
        b'1' => Severity::P1,
        b'2' => Severity::P2,
        b'3' => Severity::P3,
        _ => return None,
    };
    let rest = rest[1..].strip_prefix(']')?;
    Some((severity, rest.trim_start_matches("**").trim()))
}

/// `<title> — <path>:<line>` split; the location only when it parses as one.
fn split_location<'a>(rest: &'a str, roots: &[PathBuf]) -> (&'a str, Option<String>, Option<u32>) {
    for sep in [" — ", " – ", " - "] {
        if let Some((title, loc)) = rest.rsplit_once(sep)
            && let Some((path, line)) = location(loc, roots)
        {
            return (title, path, line);
        }
    }
    (rest, None, None)
}

/// A `path[:line[-end]]` location: `Some((path, line))` when it looks like one (`path` may be
/// `None` when it is outside the repository), `None` when it is not a location at all.
fn location(loc: &str, roots: &[PathBuf]) -> Option<(Option<String>, Option<u32>)> {
    let loc = loc.trim().trim_matches(['`', '*']).trim();
    if loc.is_empty() || loc.contains(char::is_whitespace) {
        return None;
    }
    let (path, line) = match loc.rsplit_once(':') {
        Some((p, l)) => {
            let first = l.split(['-', ':']).next().unwrap_or_default();
            (p, Some(first.parse::<u32>().ok().filter(|n| *n > 0)?))
        }
        None => (loc, None),
    };
    if !path.contains(['/', '.']) {
        return None;
    }
    let rel = relative(path, roots);
    Some(match rel {
        Some(rel) => (Some(rel), line),
        None => (None, None),
    })
}

/// `path` relative to the repository: under one of `roots` (the worktree) made relative;
/// `None` when it is still absolute, empty or leaves the repository.
fn relative(path: &str, roots: &[PathBuf]) -> Option<String> {
    let p = Path::new(path.trim());
    let rel = roots
        .iter()
        .filter(|r| !r.as_os_str().is_empty())
        .find_map(|r| p.strip_prefix(r).ok())
        .unwrap_or(p);
    let inside = rel.components().all(|c| matches!(c, Component::Normal(_)))
        && rel.components().next().is_some();
    inside.then(|| rel.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tried_list_is_bounded() {
        // Forward from now: an Instant a day in the past may not exist on a fresh machine.
        let start = Instant::now();
        let now = start
            + crate::shared::review::REVIEW_JOB_MAX_AGE.unsigned_abs()
            + Duration::from_secs(3600);
        let mut tried = HashMap::new();
        let stale = Uuid::now_v7();
        tried.insert(stale, start);
        // TRIED_CAP + 10 fresh entries, one second apart, oldest first.
        let fresh: Vec<Uuid> = (0..TRIED_CAP + 10).map(|_| Uuid::now_v7()).collect();
        for (i, id) in fresh.iter().enumerate() {
            tried.insert(*id, now - Duration::from_secs((TRIED_CAP + 10 - i) as u64));
        }
        prune_tried(&mut tried, now);
        assert_eq!(tried.len(), TRIED_CAP);
        assert!(!tried.contains_key(&stale), "past the age limit");
        assert!(
            fresh[..10].iter().all(|id| !tried.contains_key(id)),
            "the oldest go"
        );
        assert!(fresh[10..].iter().all(|id| tried.contains_key(id)));
    }

    #[test]
    fn a_full_skip_list_still_reaches_newer_work() {
        // More unrunnable jobs than the cap, oldest first, then one this worker can run.
        let queue: Vec<Uuid> = (0..TRIED_CAP + 50).map(|_| Uuid::now_v7()).collect();
        let runnable = *queue.last().unwrap();
        // The store's claim: the first job in queue order not skipped and after the cursor.
        let claim = |skip: &[Uuid], after: Option<Uuid>| {
            let from = after.map_or(0, |a| queue.iter().position(|j| *j == a).unwrap() + 1);
            queue[from..].iter().copied().find(|j| !skip.contains(j))
        };
        let start = Instant::now();
        let (mut tried, mut last) = (HashMap::new(), None);
        for turn in 0..queue.len() * 2 {
            let now = start + Duration::from_millis(turn as u64);
            let (skip, after) = claim_args(&mut tried, last, now);
            assert!(skip.len() <= TRIED_CAP);
            let Some(job) = claim(&skip, after) else {
                if after.is_some() {
                    last = None;
                }
                continue;
            };
            if job == runnable {
                return;
            }
            last = Some(job);
            tried.insert(job, now);
        }
        panic!("never reached the runnable job");
    }

    const CODEX: &str = "\
Automatic ordering can use stale draft state.

Full review comments:

- [P2] Require fresh sibling snapshots — /tmp/wt/src/delivery/stack_order.rs:735-737
  If a sibling's stored snapshot is stale, this can still classify it as a draft.
  Wait for fresh sibling snapshots.

- [P1] Preserve a human answer when retrying — /tmp/wt/src/service/order.rs:378
  A retry reuses the ordering task.
Automatic ordering can use stale draft state.

Full review comments:

- [P2] Require fresh sibling snapshots — /tmp/wt/src/delivery/stack_order.rs:735-737
  If a sibling's stored snapshot is stale, this can still classify it as a draft.
  Wait for fresh sibling snapshots.

- [P1] Preserve a human answer when retrying — /tmp/wt/src/service/order.rs:378
  A retry reuses the ordering task.
";

    fn roots() -> Vec<PathBuf> {
        vec![PathBuf::from("/tmp/wt")]
    }

    #[test]
    fn parses_codex_review_output() {
        let got = parse_findings(CODEX, &roots());
        assert_eq!(
            got,
            vec![
                Finding {
                    severity: Severity::P1,
                    title: "Preserve a human answer when retrying".into(),
                    body: "A retry reuses the ordering task.".into(),
                    path: Some("src/service/order.rs".into()),
                    line: Some(378),
                },
                Finding {
                    severity: Severity::P2,
                    title: "Require fresh sibling snapshots".into(),
                    body: "If a sibling's stored snapshot is stale, this can still classify \
                           it as a draft. Wait for fresh sibling snapshots."
                        .into(),
                    path: Some("src/delivery/stack_order.rs".into()),
                    line: Some(735),
                },
            ]
        );
    }

    #[test]
    fn codex_fails_closed() {
        // Findings parse as findings.
        assert_eq!(parse_codex(CODEX, &roots()).unwrap().len(), 2);
        // An explicit clean verdict (real Codex endings) is clean.
        for clean in [
            "codex\nThe change is consistent. I found no actionable regression in the reviewed diff.",
            "No actionable bugs found.",
            "No findings.",
        ] {
            assert_eq!(parse_codex(clean, &roots()), Ok(vec![]), "{clean}");
        }
        // Anything else is a failed review, not a clean one.
        for bad in [
            "",
            "The changed runner is consistent with the documented behavior.",
            "Review comment:\n\n* P1: something odd — src/a.rs line 3",
            "No issues here, but [P1](x) breaks src/a.rs",
        ] {
            let err = parse_codex(bad, &roots()).unwrap_err();
            assert!(err.contains("clean verdict"), "{bad}: {err}");
        }
    }

    #[test]
    fn claude_needs_its_json() {
        assert_eq!(parse_claude("{\"findings\": []}", &roots()), Ok(vec![]));
        let got = parse_claude(
            "```json\n{\"findings\": [{\"severity\": \"P2\", \"title\": \"Off by one\", \
             \"body\": \"b\", \"path\": \"/tmp/wt/src/a.rs\", \"line\": 4}, \
             {\"severity\": \"P0\", \"title\": \"Outside\", \"path\": \"/etc/x\", \"line\": 2}]}\n```",
            &roots(),
        )
        .unwrap();
        assert_eq!(
            got,
            vec![
                Finding {
                    severity: Severity::P0,
                    title: "Outside".into(),
                    body: String::new(),
                    path: None,
                    line: None,
                },
                Finding {
                    severity: Severity::P2,
                    title: "Off by one".into(),
                    body: "b".into(),
                    path: Some("src/a.rs".into()),
                    line: Some(4),
                },
            ]
        );
        for bad in [
            "No findings.",
            "",
            "{\"findings\": [{\"severity\": \"high\", \"title\": \"x\"}]}",
            "{\"verdict\": \"clean\"}",
        ] {
            assert!(parse_claude(bad, &roots()).is_err(), "{bad}");
        }
    }

    #[test]
    fn locations_outside_the_repository_are_dropped() {
        let text = "- [P0] Outside — /etc/passwd:3\n- [P3] Up — ../x.rs:1\n\
                    - **[P2] Bold** — `src/a.rs:9`\n- [P1] No location\n\
                    - [P2] Dash in title - not a path\n- [P3] Relative - src/b.rs\n";
        let got = parse_findings(text, &roots());
        let simple: Vec<_> = got
            .iter()
            .map(|f| (f.severity, f.title.as_str(), f.path.as_deref(), f.line))
            .collect();
        assert_eq!(
            simple,
            vec![
                (Severity::P0, "Outside", None, None),
                (Severity::P1, "No location", None, None),
                (Severity::P2, "Bold", Some("src/a.rs"), Some(9)),
                (Severity::P2, "Dash in title - not a path", None, None),
                (Severity::P3, "Up", None, None),
                (Severity::P3, "Relative", Some("src/b.rs"), None),
            ]
        );
    }

    #[test]
    fn badges_need_a_level_and_a_bracket() {
        assert!(badge("[P4] x").is_none());
        assert!(badge("[P1 x").is_none());
        assert!(badge("see [P1] x").is_none());
        assert_eq!(badge("  * [P3] t"), Some((Severity::P3, "t")));
    }

    #[test]
    fn limits_hold() {
        let long = format!("- [P2] {}\n  {}\n", "t".repeat(400), "b".repeat(9_000));
        let got = parse_findings(&long, &roots());
        assert_eq!(got[0].title.chars().count(), MAX_TITLE);
        assert_eq!(got[0].body.chars().count(), MAX_BODY);
        let many: String = (0..250).map(|i| format!("- [P3] f{i}\n")).collect();
        assert_eq!(parse_findings(&many, &roots()).len(), MAX_FINDINGS);
    }

    #[test]
    fn shas_are_hex() {
        assert!(is_sha("abc1234"));
        assert!(!is_sha("abc123"));
        assert!(!is_sha("--upload-pack=x"));
    }
}
