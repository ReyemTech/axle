//! The GitHub poller: one loop in `axl serve` that reads the PRs of tasks in flight and hands
//! the results to `DeliveryService`.
//!
//! Each cycle has three phases under one cap (`budget::cycle_cap`): first the PR state (each
//! repo's recently updated list, which also feeds the fallback match, and each open linked
//! PR on its own for `mergeable`), then, from the state just written, CI (check runs and
//! combined status of each open PR's head) and reviews, and last the releases, tags and
//! deployments of merged tasks waiting for Released or Deployed (`releases`, `deploys`).
//! All phases' work is planned
//! together (`budget::plan`): work not done yet goes first, then the work done longest ago,
//! round-robin across repos; what does not fit rolls to the next cycle, ahead of what this
//! one did. Every request passes one gate and counts against the cap, further review pages
//! and CI re-reads included; work the cap cuts short goes first next cycle. ETags are stored
//! only after a result is applied, and a `304` is trusted only for a row that already holds
//! that result (CI for the same commit, a snapshot, reviews, review comments); otherwise
//! the read goes out unconditionally (the PR list too, until this process has rebuilt its
//! fallback candidates; a recheck always). Every list read follows its pages (`paged`)
//! except the PR list, whose linked PRs are each read on their own. Failures pause the poller or
//! skip a repo (see `on_error`) and set the source's health, which drives the banner.
//! Nothing outside this loop waits on GitHub.

mod deploys;
pub mod releases;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use time::OffsetDateTime;

use super::api::{
    CheckRuns, CombinedStatus, IssueComment, PrFile, PullRequest, Review, ReviewComment,
};
use super::budget::{
    Backoff, PRIORITY_MOVED, PRIORITY_REST, PRIORITY_UNCLEAN, WorkItem, WorkKind, cycle_cap, plan,
};
use super::client::{
    BranchRefused, Fetched, GhError, GithubClient, MergeMethod, MergeRefused, UpdateMethod,
};
use super::review_sources::ReviewPolicy;
use crate::clock::Clock;
use crate::delivery::links::RepoRef;
use crate::domain::{
    CiState, DeliveryStage, FindingState, HealthState, PrState, ProjectDelivery, ProjectId,
    ReviewState, TaskId, TaskStatus, WakeTrigger,
};
use crate::http::{AppState, Shutdown};
use crate::service::delivery::DeliveryService;
use crate::service::delivery::auto_complete::{AutoOutcome, Verdict, verdict_with};
use crate::service::delivery::auto_merge::{
    self, AutoMergeDecision, Blocker, GateInput, GatePolicy, PrActions,
};
use crate::service::delivery::github::{CandidatePr, ci_state};
use crate::service::delivery::landing::{Landing, landing};
use crate::service::delivery::merge::{MergeCaller, MergeError};
use crate::service::delivery::review_rounds::{self, Requested, RoundAction, decide};
use crate::store::{AutoMergeMark, AutoMergeReceipt, InFlight, MAX_PR_FILES, PrSnapshot, Store};

/// Where the poller's log lines go (stderr in `axl serve`; tests capture them). Lines never
/// hold the token: they are built from `GhError`'s own words.
pub type LogSink = Arc<dyn Fn(String) + Send + Sync>;

/// The default sink: `axl: github: …` on stderr.
pub fn stderr_log() -> LogSink {
    Arc::new(|line| eprintln!("axl: github: {line}"))
}

/// How long a rejected token, or a repo GitHub does not show, waits before the next try.
const RETRY: time::Duration = time::Duration::minutes(15);
/// The health scope of the token (project scopes are project ids).
pub const TOKEN_SCOPE: &str = "token";

/// The tasks several PRs mention, with those PRs.
type Candidates = Vec<(TaskId, Vec<CandidatePr>)>;

/// One linked PR: its task and number. A task's stack holds several; each is followed on
/// its own.
type PrId = (TaskId, i64);

#[derive(Default)]
struct HandleInner {
    nudged: Mutex<HashSet<String>>,
    wake: tokio::sync::Notify,
    /// Per repo: the tasks several PRs mention, with those PRs (from the last list read).
    candidates: Mutex<HashMap<String, Candidates>>,
    /// The token's expiry, as GitHub last reported it.
    token_expires: Mutex<Option<OffsetDateTime>>,
}

/// What the rest of the server may ask of the poller; cheap to clone.
#[derive(Clone, Default)]
pub struct PollerHandle(Arc<HandleInner>);

impl PollerHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Polls `repo` on the next loop turn, at once, ahead of other work (the hook point a
    /// future GitHub webhook calls).
    pub fn nudge(&self, repo: RepoRef) {
        self.0
            .nudged
            .lock()
            .expect("nudge lock")
            .insert(repo.to_string());
        self.0.wake.notify_one();
    }

    /// The PRs that mention `task`'s short id when more than one does (kept in memory and
    /// refreshed by each list read; empty after a restart until then).
    pub fn candidates(&self, task: TaskId) -> Vec<CandidatePr> {
        self.0
            .candidates
            .lock()
            .expect("candidates lock")
            .values()
            .flatten()
            .find(|(t, _)| *t == task)
            .map(|(_, c)| c.clone())
            .unwrap_or_default()
    }

    /// When the token expires, as GitHub last reported it (`None`: no expiry, or not read
    /// yet).
    pub fn token_expires(&self) -> Option<OffsetDateTime> {
        *self.0.token_expires.lock().expect("expiry lock")
    }

    fn take_nudged(&self) -> HashSet<String> {
        std::mem::take(&mut *self.0.nudged.lock().expect("nudge lock"))
    }

    fn set_candidates(&self, repo: &RepoRef, found: Vec<(TaskId, Vec<CandidatePr>)>) {
        self.0
            .candidates
            .lock()
            .expect("candidates lock")
            .insert(repo.to_string(), found);
    }
}

/// What one cycle did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CycleReport {
    /// Requests sent (`304`s included).
    pub requests: u32,
    pub not_modified: u32,
    /// Planned work left for the next cycle.
    pub deferred: u32,
    /// `x-ratelimit-remaining` after the cycle; `None` before the first reading or once its
    /// reset has passed.
    pub remaining: Option<u32>,
    /// When the token may next be used: the backoff's end, else the rate limit's reset when
    /// `remaining` is 0; `None` when it is usable now.
    pub retry_at: Option<OffsetDateTime>,
}

#[derive(Default)]
struct PollState {
    backoff: Backoff,
    /// Repos skipped until the time given (a `404`).
    repo_skip: HashMap<String, OffsetDateTime>,
    /// When each repo's PR list was last read.
    last_list: HashMap<String, OffsetDateTime>,
    /// When each piece of work (`work_key`) was last done, so work a cycle had no room for
    /// goes first in the next.
    serviced: HashMap<String, OffsetDateTime>,
    /// Reads (`fresh_key`) the next request sends without `If-None-Match`: the unchanged
    /// half of a CI pair whose other half changed in a cycle without room to read it again.
    fresh_next: HashSet<String>,
    /// Partial list reads whose remaining pages did not fit in the cycle's request cap.
    partial_pages: HashMap<String, PartialPages>,
    /// A completed half of a CI pair, retained until the other half can be read.
    ci_reads: HashMap<String, CachedCiReads>,
    /// Per linked PR (`pr_key`): the head commit whose CI this server applied to it. A `304`
    /// on a commit's CI is trusted only for that commit: ETags are kept per commit endpoint,
    /// so another PR on the same commit, a PR pushed back to an earlier commit, or a restart
    /// reads CI unconditionally first.
    ci_applied: HashMap<String, String>,
    /// Per linked PR: the reads (`applied_key`, reviews and review comments) whose result
    /// this server applied to its current row. The same rule as `ci_applied`: a `304` is
    /// trusted only for a row that already holds the result, so a relinked PR (a new row,
    /// the old ETags still stored) or a restart reads them unconditionally first.
    reads_applied: HashSet<String>,
    /// Repos whose PR list this process has applied (the fallback candidates live only in
    /// memory): until then, and after a restart, the list is read unconditionally.
    lists_applied: HashSet<String>,
    /// Projects whose current delivery stages have been re-applied once this process, which
    /// also repairs delivering tasks already parked at their final stage.
    reconciled_stages: HashSet<ProjectId>,
    /// Per linked PR: the open finding read again by id last, where its round-robin goes on.
    finding_cursor: HashMap<PrId, i64>,
    /// Per linked PR (`pr_key`): the head commit whose changed files this server applied as
    /// `pr` reservations. The files are read again only when the head moves (and once after a
    /// restart; the store then writes nothing for an unchanged head and set).
    files_applied: HashMap<String, String>,
    /// Per linked PR (`pr_key`): the changed files read so far for a head whose list did not
    /// fit in one cycle's cap, and the page to go on from.
    files_partial: HashMap<String, FilesPartial>,
    /// Per linked PR of a delivering task: its head and review cursors (`verdict_key`) when
    /// its review state was last read for `delivery.auto_complete`. It is read again only
    /// once they move (and once after a restart), so a PR waiting for its merge costs
    /// nothing.
    verdicts_seen: HashMap<PrId, String>,
    /// Per linked PR of a claimed task: its last complete review-state read, with the head
    /// and review cursors (`verdict_key`) it was read at. A stack with more open PRs than one
    /// cycle's cap reads only some of them each cycle; the others count with their earlier
    /// read while nothing moved since, so the stack can be found clean over several cycles.
    /// Draft and thread resolution are seen only by a new read, so a read counts for at most
    /// `VERDICT_READ_TTL`.
    verdict_reads: HashMap<PrId, (String, Verdict, OffsetDateTime)>,
    /// Per PR (`pr_key`): the login that opened it, from the last fresh PR read. Review
    /// replies by it in existing threads do not wake the owner (the agent's own `gh` replies
    /// post as that account). Unknown after a restart until the PR is read again: until
    /// then every review comment wakes, as before.
    pr_authors: HashMap<String, String>,
    /// Release, tag and deployment state (see `releases` and `deploys`).
    stages: releases::StageState,
    /// Per linked PR (`pr_key`): a head and its patch hash (`review_rounds::patch_hash`),
    /// from the changed-files read; `None` when the list was cut short or a patch is
    /// unknown. A review round is requested only once the head's hash is known, so a
    /// rebase-only push can carry the last review forward instead.
    diff_hashes: HashMap<String, (String, Option<String>)>,
    /// Per linked PR of a claimed task: `rounds_key` and when its review state was last read
    /// for its review rounds, so a project without `delivery.auto_complete` reads it again
    /// only once something moved, or after `VERDICT_READ_TTL` (thread resolution leaves no
    /// trace in the REST reads).
    rounds_seen: HashMap<PrId, (String, OffsetDateTime)>,
    /// Per linked PR under `delivery.auto_merge`: `rounds_key` and when its review state was
    /// last read for the auto-merge gate, so it is read again once something moved, or after
    /// `VERDICT_READ_TTL` (GitHub's merge state and thread resolution leave no REST trace).
    merge_seen: HashMap<PrId, (String, OffsetDateTime)>,
}

/// The projects in flight under `delivery.auto_merge`, each with whether
/// `delivery.native_auto_merge` is `auto`.
type MergeProjects = HashMap<ProjectId, bool>;

/// The PR an auto-merge step acts on (`Poller::update_branch`, `enable_native`, `deny`).
struct AutoMergeStep<'a> {
    task: &'a crate::domain::Task,
    number: i64,
    head: &'a str,
    repo: &'a RepoRef,
    node_id: Option<&'a str>,
    base: &'a str,
}

/// Why a merge failed for the merge token's rights (a `403`, branch protection, no access),
/// in our words; `None`: another failure.
fn token_denied(e: &MergeError) -> Option<String> {
    let r = match e {
        MergeError::Refused(r) | MergeError::PendingResult(r) => r,
        MergeError::NoCredential => return Some("no merge token is configured".into()),
        _ => return None,
    };
    match r {
        MergeRefused::Forbidden => Some("GitHub answered 403 (forbidden) to the merge".into()),
        MergeRefused::Protected => {
            Some("branch protection does not let it merge into this branch".into())
        }
        MergeRefused::NoAccess => Some("it has no access to the repository".into()),
        MergeRefused::NoMergeToken => Some("no merge token is configured".into()),
        _ => None,
    }
}

struct PartialPages {
    body: PartialPageBody,
    next_page: u32,
    etag: Option<String>,
    key: String,
}

enum PartialPageBody {
    Checks(CheckRuns),
    Status(CombinedStatus),
    Reviews(Vec<Review>),
    ReviewComments(Vec<ReviewComment>),
    Conversation(Vec<IssueComment>),
}

struct CachedRead<T> {
    body: T,
    etag: Option<String>,
    key: String,
}

impl<T> CachedRead<T> {
    fn into_fetched(self) -> Fetched<T> {
        Fetched::Fresh {
            body: self.body,
            etag: self.etag,
            key: self.key,
            next_page: None,
        }
    }
}

#[derive(Default)]
struct CachedCiReads {
    checks: Option<CachedRead<CheckRuns>>,
    status: Option<CachedRead<CombinedStatus>>,
}

impl CachedCiReads {
    fn is_empty(&self) -> bool {
        self.checks.is_none() && self.status.is_none()
    }
}

/// A PR's changed-files list read part way (see `PollState::files_partial`).
struct FilesPartial {
    sha: String,
    names: Vec<String>,
    /// Each file's part of the head's patch hash (`review_rounds::file_digest`).
    digests: Vec<String>,
    next_page: u32,
}

impl PollState {
    /// Forgets everything applied to the rows of `in_flight` that hold no snapshot yet (a
    /// new link, or a relink of a PR read before): their reads go out unconditionally.
    fn forget_unfilled(&mut self, in_flight: &[InFlight]) {
        for f in in_flight.iter().filter(|f| f.pr.head_sha.is_none()) {
            let (Some(repo), Some(n)) = (RepoRef::parse(&f.pr.repo), f.pr.number) else {
                continue;
            };
            let key = pr_key(&repo, n);
            self.ci_applied.remove(&key);
            self.files_applied.remove(&key);
            self.files_partial.remove(&key);
            self.reads_applied.remove(&applied_key(&key, READ_REVIEWS));
            self.reads_applied.remove(&applied_key(&key, READ_COMMENTS));
            self.reads_applied
                .remove(&applied_key(&key, READ_CONVERSATION));
        }
    }

    /// Sends `path` without `If-None-Match` unless `read` was applied to this PR's row.
    fn fresh_unless_applied(&mut self, repo: &RepoRef, n: i64, read: &str, path: &str) {
        if !self
            .reads_applied
            .contains(&applied_key(&pr_key(repo, n), read))
        {
            self.fresh_next.insert(fresh_key(repo, path));
        }
    }

    /// Forgets the applied CI of `pr` when its head moved off that commit (the store has
    /// just cleared its CI).
    /// Also forgets its applied files once it is no longer open (the store has just cleared
    /// them), so a reopened PR's files are read again.
    /// Remembers who opened it (`pr_authors`).
    fn head_seen(&mut self, repo: &RepoRef, pr: &PullRequest) {
        let key = pr_key(repo, pr.number);
        if let Some(user) = &pr.user {
            self.pr_authors.insert(key.clone(), user.login.clone());
        }
        if self.ci_applied.get(&key) != Some(&pr.head.sha) {
            self.ci_applied.remove(&key);
        }
        if pr.state != "open" {
            self.files_applied.remove(&key);
            self.files_partial.remove(&key);
        }
    }
}

/// What to do after a failed request.
enum Flow {
    /// End the cycle (the token or GitHub itself is the problem).
    Stop,
    /// Skip the rest of this repo's work.
    SkipRepo,
    /// Skip only this request.
    Next,
}

/// One cycle's bookkeeping.
struct Run {
    report: CycleReport,
    cap: u32,
    stopped: bool,
    ok_repos: HashSet<String>,
    skip: HashSet<String>,
    /// Repos rechecked this cycle (a nudge): every read goes out unconditionally.
    fresh_repos: HashSet<String>,
}

impl Run {
    fn left(&self) -> u32 {
        self.cap.saturating_sub(self.report.requests)
    }
}

/// A qualifying repo: its projects with stages and the GitHub source on.
struct RepoWork {
    repo: RepoRef,
    projects: Vec<ProjectId>,
    /// Those projects' delivery settings, in the same order.
    deliveries: Vec<ProjectDelivery>,
}

pub struct Poller {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    delivery: Arc<DeliveryService>,
    client: GithubClient,
    ceiling: u32,
    poll: Duration,
    log: LogSink,
    handle: PollerHandle,
    state: tokio::sync::Mutex<PollState>,
    metrics: Arc<crate::metrics::Metrics>,
    /// Per PR (`repo#number`): the head and state of the last `axle/gate` status posted, so
    /// a status is sent only when it changes.
    gate_posted: std::sync::Mutex<HashMap<String, (String, &'static str)>>,
}

fn hex(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Poller {
    pub fn new(state: &AppState, client: GithubClient, log: LogSink) -> Self {
        Self {
            store: state.store.clone(),
            clock: state.clock.clone(),
            delivery: state.delivery.clone(),
            client: client.with_metrics(state.metrics.clone()),
            ceiling: state.config.github.max_requests,
            poll: state.config.github.poll,
            log,
            handle: state.poller.clone().unwrap_or_default(),
            state: tokio::sync::Mutex::new(PollState::default()),
            metrics: state.metrics.clone(),
            gate_posted: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// A poller over `state.github`'s read provider, sharing `state.poller`'s handle; `None`
    /// when the state has no GitHub provider (the source is off).
    pub fn from_state(state: &AppState, log: LogSink) -> Option<Self> {
        let github = state.github.as_ref()?;
        let client = GithubClient::new(
            state.config.github.api_url.clone(),
            github.read.clone(),
            state.store.clone(),
            state.clock.clone(),
        );
        Some(Self::new(state, client, log))
    }

    pub fn handle(&self) -> PollerHandle {
        self.handle.clone()
    }

    /// Polls until `shutdown`: a cycle, then the interval (or a nudge). Each cycle runs in
    /// its own task, so a panic is logged and the loop goes on.
    pub async fn run(self: Arc<Self>, shutdown: Shutdown) {
        loop {
            let me = self.clone();
            if let Err(e) = tokio::spawn(async move { me.cycle().await }).await
                && e.is_panic()
            {
                (self.log)("GitHub poller cycle panicked; restarting".into());
            }
            tokio::select! {
                () = tokio::time::sleep(self.poll) => {}
                () = self.handle.0.wake.notified() => {}
                () = shutdown.wait() => return,
            }
        }
    }

    /// The repos to poll: those of projects with enabled stages, the GitHub source on and a
    /// repo. Projects without stages never cause a request.
    async fn repos(&self) -> Result<BTreeMap<String, RepoWork>, String> {
        let mut repos: BTreeMap<String, RepoWork> = BTreeMap::new();
        for d in self
            .store
            .list_project_delivery()
            .await
            .map_err(|e| e.to_string())?
        {
            if d.stages.is_empty() || !d.github_enabled {
                continue;
            }
            let Some(repo) = d.repo.as_deref().and_then(RepoRef::parse) else {
                continue;
            };
            let w = repos.entry(repo.to_string()).or_insert_with(|| RepoWork {
                repo,
                projects: Vec::new(),
                deliveries: Vec::new(),
            });
            w.projects.push(d.project_id);
            w.deliveries.push(d);
        }
        Ok(repos)
    }

    /// One cycle (see the module comment) under the binary's own cap, reported in
    /// `axl_github_cycle_*`.
    pub async fn cycle(&self) -> CycleReport {
        self.cycle_once(u32::MAX).await
    }

    /// One cycle under `min(cap, cycle_cap(remaining, AXL_GITHUB_MAX_REQUESTS_PER_CYCLE))`
    /// requests, for an embedder that shares one budget between several scopes' pollers.
    /// The report says how much budget is left (`remaining`) and when to call again at the
    /// earliest (`retry_at`).
    pub async fn cycle_once(&self, cap: u32) -> CycleReport {
        let _timer = self
            .metrics
            .tick_timer(crate::metrics::TickLoop::GithubPoller);
        let mut report = self.run_cycle(cap).await;
        self.metrics.github_cycle(report.requests, report.deferred);
        let now = self.clock.now();
        let rate = self.client.rate();
        report.remaining = rate
            .remaining
            .filter(|_| rate.reset.is_none_or(|r| r > now));
        let backoff = self.state.lock().await.backoff.until().filter(|u| *u > now);
        report.retry_at = backoff.or_else(|| {
            (report.remaining == Some(0))
                .then_some(rate.reset)
                .flatten()
        });
        report
    }

    async fn run_cycle(&self, cap: u32) -> CycleReport {
        let mut st = self.state.lock().await;
        let now = self.clock.now();
        if !st.backoff.ready(now) {
            return CycleReport::default();
        }
        let repos = match self.repos().await {
            Ok(r) => r,
            Err(e) => {
                (self.log)(format!("cannot read delivery settings: {e}"));
                return CycleReport::default();
            }
        };
        // Re-applying the current stage configuration runs the same guarded child-before-
        // parent completion path as a settings save. Do it once per process so databases
        // with a task already at their last stage are repaired without rewriting task history
        // on every poll cycle.
        let deliveries: Vec<ProjectDelivery> = match self.store.list_project_delivery().await {
            Ok(deliveries) => deliveries
                .into_iter()
                .filter(|d| !d.stages.is_empty() && !st.reconciled_stages.contains(&d.project_id))
                .collect(),
            Err(e) => {
                (self.log)(format!(
                    "cannot list delivery settings for reconciliation: {e}"
                ));
                Vec::new()
            }
        };
        for delivery in deliveries {
            match self
                .delivery
                .reconcile_final_stages(delivery.project_id)
                .await
            {
                Ok(_) => {
                    st.reconciled_stages.insert(delivery.project_id);
                }
                Err(e) => (self.log)(format!(
                    "cannot reconcile final delivery stage for {}: {e}",
                    delivery.project_id
                )),
            }
        }
        if repos.is_empty() {
            return CycleReport::default();
        }
        let nudged = self.handle.take_nudged();
        let mut run = Run {
            report: CycleReport::default(),
            cap: {
                // A reading from before the last reset says nothing about the budget now.
                let rate = self.client.rate();
                let remaining = rate
                    .remaining
                    .filter(|_| rate.reset.is_none_or(|r| r > now));
                cycle_cap(remaining, self.ceiling).min(cap)
            },
            stopped: false,
            ok_repos: HashSet::new(),
            fresh_repos: nudged.clone(),
            skip: repos
                .keys()
                .filter(|r| st.repo_skip.get(*r).is_some_and(|until| now < *until))
                .cloned()
                .collect(),
        };
        let first = |repo: &str, at: OffsetDateTime| {
            if nudged.contains(repo) {
                OffsetDateTime::UNIX_EPOCH
            } else {
                at
            }
        };

        // Both phases' work is planned together, so neither can starve the other: what a
        // cycle had no room for goes first in the next (see `WorkItem::rank`).
        let stack_rows = self.in_flight().await;
        let in_flight = stack_rows.clone();
        st.forget_unfilled(&in_flight);
        let mut active_pages = HashSet::new();
        let mut active_ci = HashSet::new();
        for f in &in_flight {
            let (Some(repo), Some(n)) = (RepoRef::parse(&f.pr.repo), f.pr.number) else {
                continue;
            };
            for path in [reviews_path(n), comments_path(n), conversation_path(n)] {
                active_pages.insert(fresh_key(&repo, &path));
            }
            if let Some(sha) = f.pr.head_sha.as_deref().filter(|sha| hex(sha)) {
                active_pages.insert(fresh_key(&repo, &checks_path(sha)));
                active_pages.insert(fresh_key(&repo, &status_path(sha)));
                active_ci.insert(fresh_key(&repo, &checks_path(sha)));
            }
        }
        st.partial_pages.retain(|k, _| active_pages.contains(k));
        st.ci_reads.retain(|k, _| active_ci.contains(k));
        let open = self.open_findings(&in_flight).await;
        // Task items first: on a tie, a deferred PR goes before the repo's list again. Every
        // open PR of a task's stack is planned on its own.
        let mut items = Vec::new();
        // The PRs in flight, for `landing`: a merged PR whose stack waits on one of them.
        let known: Vec<crate::domain::TaskPr> = in_flight.iter().map(|f| f.pr.clone()).collect();
        for f in &in_flight {
            let (Some(repo), Some(n)) = (RepoRef::parse(&f.pr.repo), f.pr.number) else {
                continue;
            };
            // A PR merged into the branch of a parent still open (and in flight, so its own
            // read is planned here) is not read again: its stage waits on that parent, and
            // the parent's merge settles it (`settle_followers`).
            let merged_but_unadvanced = f.pr.state == PrState::Merged
                && f.task
                    .delivery_stage
                    .is_none_or(|stage| stage < DeliveryStage::Merged)
                && !matches!(landing(&f.pr, &known), Landing::Follows { .. });
            if (f.pr.state == PrState::Open || merged_but_unadvanced)
                && repos.contains_key(&f.pr.repo)
                && !run.skip.contains(&f.pr.repo)
            {
                items.push(WorkItem {
                    waiting_since: first(&f.pr.repo, f.waiting_since),
                    priority: priority(f, &st.ci_applied, &open),
                    repo,
                    task: Some(f.task.id),
                    pr: Some(n),
                    kind: WorkKind::Pull(n),
                    serviced: None,
                });
            }
        }
        for (key, w) in &repos {
            if run.skip.contains(key) {
                continue;
            }
            items.push(WorkItem {
                repo: w.repo.clone(),
                task: None,
                pr: None,
                priority: PRIORITY_REST,
                kind: WorkKind::PullList,
                waiting_since: first(
                    key,
                    st.last_list
                        .get(key)
                        .copied()
                        .unwrap_or(OffsetDateTime::UNIX_EPOCH),
                ),
                serviced: None,
            });
        }
        // Phase 2's work as it stands now; phase 2 rebuilds it from what phase 1 writes.
        let (auto, merge) = self.auto_projects(&in_flight).await;
        items.extend(review_work(
            &in_flight,
            &repos,
            &run.skip,
            &first,
            &open,
            &st.finding_cursor,
            &st.files_applied,
            &st.ci_applied,
            &st.verdicts_seen,
            &auto,
            &st.rounds_seen,
            (&merge, &st.merge_seen),
            now,
        ));
        // Phase 3's work: releases, tags and deployments for tasks waiting on them.
        items.extend(releases::stage_work(&in_flight, &repos, &run.skip, &first));
        for item in &mut items {
            item.serviced = st.serviced.get(&work_key(item)).copied();
        }
        // Work no longer wanted is forgotten, except the refresh times of findings still open
        // on a PR in flight: at most `FINDING_CHECKS` of them are planned a cycle, and the
        // others must keep their place in the round-robin (oldest refreshed first).
        let mut wanted: HashSet<String> = items.iter().map(work_key).collect();
        for f in &in_flight {
            if let (Some(repo), Some(ids)) = (
                RepoRef::parse(&f.pr.repo),
                pr_id(f).and_then(|id| open.get(&id)),
            ) {
                wanted.extend(ids.iter().map(|id| finding_key(&repo, *id)));
            }
        }
        st.serviced.retain(|k, _| wanted.contains(k));
        st.finding_cursor.retain(|p, _| open.contains_key(p));
        st.verdicts_seen
            .retain(|p, _| in_flight.iter().any(|f| pr_id(f) == Some(*p)));
        st.verdict_reads
            .retain(|p, _| in_flight.iter().any(|f| pr_id(f) == Some(*p)));
        st.rounds_seen
            .retain(|p, _| in_flight.iter().any(|f| pr_id(f) == Some(*p)));
        st.merge_seen
            .retain(|p, _| in_flight.iter().any(|f| pr_id(f) == Some(*p)));
        st.diff_hashes.retain(|k, _| {
            in_flight.iter().any(|f| {
                f.pr.state == PrState::Open
                    && RepoRef::parse(&f.pr.repo)
                        .zip(f.pr.number)
                        .is_some_and(|(r, n)| pr_key(&r, n) == *k)
            })
        });
        let (batch, deferred) = plan(items, run.left());
        run.report.deferred += deferred;
        let chosen: HashSet<String> = batch.iter().map(work_key).collect();

        // Phase 1: PR state. The lists go first: they link a task's unreported stack PRs
        // before any read of a linked PR applies a merge that would finish the task.
        let mut listed_prs = HashSet::new();
        let mut retargeted_merged_parents = HashSet::new();
        let mut retargeted_children = HashMap::new();
        let lists = batch
            .iter()
            .filter(|i| matches!(i.kind, WorkKind::PullList));
        let pulls = batch.iter().filter(|i| matches!(i.kind, WorkKind::Pull(_)));
        for item in lists.chain(pulls) {
            if run.stopped {
                break;
            }
            let key = item.repo.to_string();
            if run.skip.contains(&key) {
                continue;
            }
            if run.left() < item.kind.cost() {
                run.report.deferred += 1;
                continue;
            }
            st.serviced.insert(work_key(item), now);
            let projects = &repos[&key].projects;
            match item.kind {
                WorkKind::PullList => {
                    let path = "/pulls?state=all&sort=updated&direction=desc&per_page=50";
                    if !st.lists_applied.contains(&key) {
                        st.fresh_next.insert(fresh_key(&item.repo, path));
                    }
                    let Some(got) = self
                        .request::<Vec<PullRequest>>(&mut st, &mut run, &item.repo, projects, path)
                        .await
                    else {
                        continue;
                    };
                    st.last_list.insert(key.clone(), now);
                    if let Fetched::Fresh {
                        body, etag, key, ..
                    } = got
                    {
                        listed_prs
                            .extend(body.iter().map(|pull| (item.repo.to_string(), pull.number)));
                        let mut linked: HashSet<i64> = stack_rows
                            .iter()
                            .filter(|f| f.pr.repo == item.repo.to_string())
                            .filter_map(|f| f.pr.number)
                            .collect();
                        let mut current: HashSet<i64> = in_flight
                            .iter()
                            .filter(|f| f.pr.repo == item.repo.to_string())
                            .filter_map(|f| f.pr.number)
                            .collect();
                        let mut ok = true;
                        let restack_ok = match self
                            .notify_rewritten_stacks(
                                &mut st,
                                &mut run,
                                &item.repo,
                                projects,
                                &body,
                                &stack_rows,
                            )
                            .await
                        {
                            Ok(complete) => complete,
                            Err(e) => {
                                ok = false;
                                (self.log)(format!("stack restack notice failed: {e}"));
                                false
                            }
                        };
                        // Link previously unreported stack PRs before applying merge state
                        // from an already linked parent; applying the parent can complete
                        // its task and remove it from fallback candidates.
                        match self.delivery.link_fallback(&item.repo, &body).await {
                            Ok(found) => self.handle.set_candidates(&item.repo, found),
                            Err(e) => {
                                ok = false;
                                (self.log)(format!("fallback match failed: {e}"));
                            }
                        }
                        // A fallback link writes a PR row during this list pass. Refresh the
                        // rows so the child participates in retargeting and is not treated as
                        // an untracked snapshot below. Keep the cycle-start parent snapshot:
                        // it identifies the branch that was merged and remains useful if a
                        // retarget read must be retried.
                        let mut retarget_rows = stack_rows.clone();
                        let mut rows_refreshed = true;
                        match self.store.delivery_in_flight().await {
                            Ok(rows) => {
                                for row in rows
                                    .iter()
                                    .filter(|row| row.pr.repo == item.repo.to_string())
                                {
                                    let Some(number) = row.pr.number else {
                                        continue;
                                    };
                                    linked.insert(number);
                                    current.insert(number);
                                    if !stack_rows
                                        .iter()
                                        .any(|previous| previous.pr.url == row.pr.url)
                                    {
                                        retarget_rows.push(row.clone());
                                    }
                                }
                            }
                            Err(e) => {
                                rows_refreshed = false;
                                ok = false;
                                let repo_key = item.repo.to_string();
                                run.skip.insert(repo_key.clone());
                                run.ok_repos.remove(&repo_key);
                                (self.log)(format!(
                                    "cannot refresh linked PRs before stack retarget: {e}"
                                ));
                            }
                        }
                        // The list can fill in a base relationship for newly linked PRs, but
                        // preserve stored bases on existing rows: a child may already have
                        // been retargeted by GitHub, and its old base identifies the merged
                        // parent that still needs to be reported to its owner.
                        for row in &mut retarget_rows {
                            let Some(number) = row.pr.number else {
                                continue;
                            };
                            if let Some(pull) = body.iter().find(|pull| pull.number == number)
                                && pull.state == "open"
                                && pull.merged_at.is_none()
                                && !pull.base.ref_.is_empty()
                                && row.pr.base_ref.is_none()
                            {
                                row.pr.base_ref = Some(pull.base.ref_.clone());
                            }
                        }
                        // Retarget merged-parent children before applying the merge. Applying
                        // a merged parent can complete its task and remove the row needed to
                        // discover its children on a retry of this list pass.
                        let mut retarget_ok = rows_refreshed;
                        let mut list_retargeted_children = HashSet::new();
                        let mut detached_children = HashSet::new();
                        let mut stack_pulls = body.clone();
                        if restack_ok && retarget_ok {
                            match self
                                .retarget_merged_children(
                                    &mut st,
                                    &mut run,
                                    &item.repo,
                                    projects,
                                    &body,
                                    &retarget_rows,
                                )
                                .await
                            {
                                Ok((complete, refreshed_children, detached)) => {
                                    retarget_ok = complete;
                                    detached_children.extend(detached.iter().copied());
                                    list_retargeted_children.extend(detached);
                                    if complete {
                                        retargeted_merged_parents.extend(
                                            body.iter()
                                                .filter(|pull| pull.merged_at.is_some())
                                                .map(|pull| (item.repo.to_string(), pull.number)),
                                        );
                                    }
                                    for (number, refreshed) in refreshed_children {
                                        if let Some(pull) = stack_pulls
                                            .iter_mut()
                                            .find(|pull| pull.number == number)
                                        {
                                            *pull = refreshed;
                                        }
                                        list_retargeted_children.insert(number);
                                        if let Some(pull) =
                                            stack_pulls.iter().find(|pull| pull.number == number)
                                        {
                                            retargeted_children.insert(
                                                (item.repo.to_string(), number),
                                                pull.clone(),
                                            );
                                        }
                                    }
                                    ok &= complete;
                                    if !complete {
                                        // Do not let the later single-PR work item apply a
                                        // merge from this same list before its failed child
                                        // retarget read is retried.
                                        let repo_key = item.repo.to_string();
                                        run.skip.insert(repo_key.clone());
                                        run.ok_repos.remove(&repo_key);
                                    }
                                }
                                Err(e) => {
                                    retarget_ok = false;
                                    ok = false;
                                    let repo_key = item.repo.to_string();
                                    run.skip.insert(repo_key.clone());
                                    run.ok_repos.remove(&repo_key);
                                    (self.log)(format!("stack retarget failed: {e}"));
                                }
                            }
                        }
                        if restack_ok && retarget_ok {
                            for pr in body.iter().filter(|p| {
                                linked.contains(&p.number)
                                    && current.contains(&p.number)
                                    && !list_retargeted_children.contains(&p.number)
                            }) {
                                let done = self
                                    .applied(self.delivery.apply_pr(&item.repo, pr, false).await);
                                if done {
                                    st.head_seen(&item.repo, pr);
                                }
                                ok &= done;
                            }
                            for pr in body.iter().filter(|p| {
                                linked.contains(&p.number) && !current.contains(&p.number)
                            }) {
                                let snapshot = crate::service::delivery::github::snapshot(
                                    &item.repo, pr, false,
                                );
                                if let Err(e) = self
                                    .store
                                    .update_pr_snapshot(&snapshot, self.clock.now())
                                    .await
                                {
                                    ok = false;
                                    (self.log)(format!(
                                        "cannot refresh stacked ancestor PR #{}: {e}",
                                        pr.number
                                    ));
                                }
                            }
                        }
                        if restack_ok && retarget_ok {
                            if let Err(e) = self.sync_stack_parents(&item.repo, &stack_pulls).await
                            {
                                ok = false;
                                (self.log)(format!("stack parent sync failed: {e}"));
                            }
                            for row in retarget_rows.iter().filter(|row| {
                                row.pr
                                    .number
                                    .is_some_and(|n| detached_children.contains(&n))
                            }) {
                                if let Err(e) = self.store.clear_pr_stack_parent(&row.pr.url).await
                                {
                                    ok = false;
                                    (self.log)(format!(
                                        "cannot clear handled stack parent for PR #{}: {e}",
                                        row.pr.number.unwrap_or_default()
                                    ));
                                }
                            }
                        }
                        if ok {
                            st.lists_applied.insert(item.repo.to_string());
                            self.commit(&key, etag).await;
                        }
                    }
                }
                WorkKind::Pull(n) => {
                    let path = format!("/pulls/{n}");
                    if in_flight.iter().any(|f| {
                        Some(f.task.id) == item.task
                            && f.pr.number == Some(n)
                            && (f.pr.head_sha.is_none()
                                || (f.pr.state == PrState::Merged
                                    && f.task
                                        .delivery_stage
                                        .is_none_or(|stage| stage < DeliveryStage::Merged)))
                    }) {
                        // A row without a snapshot, or a merge whose stage write may have
                        // been interrupted after its snapshot committed: a `304` would leave
                        // it unreconciled.
                        st.fresh_next.insert(fresh_key(&item.repo, &path));
                    }
                    if let Some(Fetched::Fresh {
                        body: fetched_body,
                        etag,
                        key,
                        ..
                    }) = self
                        .request::<PullRequest>(&mut st, &mut run, &item.repo, projects, &path)
                        .await
                    {
                        let mut body = fetched_body;
                        if let Some(retargeted) =
                            retargeted_children.get(&(item.repo.to_string(), n))
                        {
                            // This Pull read may be newer than the GET used to retarget the
                            // child. Keep its head and state, carrying over only the base
                            // that the earlier PATCH changed.
                            body.base.ref_ = retargeted.base.ref_.clone();
                        }
                        let rewritten_parent = stack_rows.iter().any(|parent| {
                            parent.pr.repo == item.repo.to_string()
                                && parent.pr.number == Some(n)
                                && parent.pr.state == PrState::Open
                                && parent.pr.head_sha.as_deref() != Some(body.head.sha.as_str())
                                && parent.pr.head_ref.as_deref().is_some_and(|parent_ref| {
                                    stack_rows.iter().any(|child| {
                                        child.pr.repo == parent.pr.repo
                                            && child.pr.state == PrState::Open
                                            && child.pr.base_ref.as_deref() == Some(parent_ref)
                                    })
                                })
                        });
                        if body.merged_at.is_some()
                            && !retargeted_merged_parents.contains(&(item.repo.to_string(), n))
                        {
                            let (complete, refreshed_children, _detached_children) = match self
                                .retarget_merged_children(
                                    &mut st,
                                    &mut run,
                                    &item.repo,
                                    projects,
                                    std::slice::from_ref(&body),
                                    &stack_rows,
                                )
                                .await
                            {
                                Ok(result) => result,
                                Err(e) => {
                                    (self.log)(format!("stack retarget failed: {e}"));
                                    let repo_key = item.repo.to_string();
                                    run.skip.insert(repo_key.clone());
                                    run.ok_repos.remove(&repo_key);
                                    continue;
                                }
                            };
                            if !complete {
                                let repo_key = item.repo.to_string();
                                run.skip.insert(repo_key.clone());
                                run.ok_repos.remove(&repo_key);
                                continue;
                            }
                            retargeted_merged_parents.insert((item.repo.to_string(), n));
                            if !refreshed_children.is_empty() {
                                let mut stack_pulls = vec![body.clone()];
                                stack_pulls.extend(refreshed_children.into_values());
                                if let Err(e) =
                                    self.sync_stack_parents(&item.repo, &stack_pulls).await
                                {
                                    (self.log)(format!("stack parent sync failed: {e}"));
                                    let repo_key = item.repo.to_string();
                                    run.skip.insert(repo_key.clone());
                                    run.ok_repos.remove(&repo_key);
                                    continue;
                                }
                            }
                        }
                        if rewritten_parent && listed_prs.contains(&(item.repo.to_string(), n)) {
                            // The list path already compared this parent. If its notice failed,
                            // keep the stored head stale so the next list read retries it.
                            continue;
                        }
                        if rewritten_parent {
                            match self
                                .notify_rewritten_stacks(
                                    &mut st,
                                    &mut run,
                                    &item.repo,
                                    projects,
                                    std::slice::from_ref(&body),
                                    &stack_rows,
                                )
                                .await
                            {
                                Ok(true) => {
                                    if self.applied(
                                        self.delivery.apply_pr(&item.repo, &body, true).await,
                                    ) {
                                        st.head_seen(&item.repo, &body);
                                        self.commit(&key, etag).await;
                                    }
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    (self.log)(format!("stack restack notice failed: {e}"));
                                }
                            }
                        } else if self
                            .applied(self.delivery.apply_pr(&item.repo, &body, true).await)
                        {
                            st.head_seen(&item.repo, &body);
                            self.commit(&key, etag).await;
                        }
                    }
                }
                _ => {}
            }
        }

        // Phase 2: CI and reviews, from the state phase 1 wrote.
        if !run.stopped {
            self.checks_and_reviews(&mut st, &mut run, &repos, &chosen, now)
                .await;
        }

        // Phase 3: releases, tags and deployments, from the merges phase 1 wrote.
        if !run.stopped {
            self.stage_phase(&mut st, &mut run, &repos, &batch, now)
                .await;
        }

        if let Some(t) = self.client.rate().token_expires {
            *self.handle.0.token_expires.lock().expect("expiry lock") = Some(t);
        }
        if !run.stopped && run.report.requests > 0 {
            st.backoff.on_success();
            self.health(TOKEN_SCOPE, HealthState::Ok, None).await;
            for key in &run.ok_repos {
                st.repo_skip.remove(key);
                for p in &repos[key].projects {
                    self.health(&p.to_string(), HealthState::Ok, None).await;
                }
            }
        }
        run.report
    }

    async fn checks_and_reviews(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repos: &BTreeMap<String, RepoWork>,
        chosen: &HashSet<String>,
        now: OffsetDateTime,
    ) {
        let in_flight = self.in_flight().await;
        st.forget_unfilled(&in_flight);
        let open = self.open_findings(&in_flight).await;
        let (auto, merge) = self.auto_projects(&in_flight).await;
        let mut batch: Vec<WorkItem> = review_work(
            &in_flight,
            repos,
            &run.skip,
            &|_: &str, at| at,
            &open,
            &st.finding_cursor,
            &st.files_applied,
            &st.ci_applied,
            &st.verdicts_seen,
            &auto,
            &st.rounds_seen,
            (&merge, &st.merge_seen),
            now,
        )
        .into_iter()
        .filter(|i| chosen.contains(&work_key(i)))
        .collect();
        // In the plan's order, so work a cycle cut short (a further review page took its
        // room) goes first in the next.
        for item in &mut batch {
            item.serviced = st.serviced.get(&work_key(item)).copied();
        }
        batch.sort_by_key(WorkItem::rank);

        type Got<T> = Option<Fetched<T>>;
        type ReviewReads = (
            Got<Vec<Review>>,
            Got<Vec<ReviewComment>>,
            Got<Vec<IssueComment>>,
        );
        let mut checks: HashMap<PrId, (Got<CheckRuns>, Got<CombinedStatus>)> = HashMap::new();
        let mut reviews: HashMap<PrId, ReviewReads> = HashMap::new();
        // Per PR: the open findings read again (fresh), and those GitHub no longer has.
        let mut refreshed: HashMap<PrId, FindingReads> = HashMap::new();
        // Per PR: the findings whose by-id read was answered this cycle.
        let mut read_findings: HashMap<PrId, HashSet<i64>> = HashMap::new();
        // Per PR: the head commit and the changed files read at it (cut short or not).
        let mut files: HashMap<PrId, (String, Vec<String>, bool)> = HashMap::new();
        // Per task, the PRs whose review state is read last, from the state this cycle
        // wrote (tasks in the order first planned).
        let mut verdicts: Vec<(TaskId, Vec<i64>)> = Vec::new();
        for item in batch {
            if run.stopped {
                return;
            }
            let key = item.repo.to_string();
            if run.skip.contains(&key) {
                continue;
            }
            let (Some(task), Some(number)) = (item.task, item.pr) else {
                continue;
            };
            let id: PrId = (task, number);
            let row = in_flight
                .iter()
                .find(|f| f.task.id == task && f.pr.number == Some(number));
            if matches!(&item.kind, WorkKind::Ci(sha) if !hex(sha)) {
                continue;
            }
            if run.left() < item.kind.cost() {
                run.report.deferred += 1;
                continue;
            }
            let deferred = run.report.deferred;
            let previous = st.serviced.insert(work_key(&item), now);
            let projects = &repos[&key].projects;
            match &item.kind {
                WorkKind::Ci(sha) if hex(sha) => {
                    if st.ci_applied.get(&pr_key(&item.repo, number)) != Some(sha) {
                        // Nothing applied for this commit yet: a `304` would say nothing.
                        st.fresh_next
                            .insert(fresh_key(&item.repo, &checks_path(sha)));
                        st.fresh_next
                            .insert(fresh_key(&item.repo, &status_path(sha)));
                    }
                    let ci_key = fresh_key(&item.repo, &checks_path(sha));
                    let mut pending = st.ci_reads.remove(&ci_key).unwrap_or_default();
                    let checks_path = checks_path(sha);
                    let runs = match pending.checks.take() {
                        Some(cached) => Some(cached.into_fetched()),
                        None => {
                            self.paged(st, run, &item.repo, projects, &checks_path, &|_| false)
                                .await
                        }
                    };
                    if run.stopped || run.skip.contains(&key) {
                        if matches!(&runs, Some(Fetched::NotModified)) {
                            st.fresh_next.insert(fresh_key(&item.repo, &checks_path));
                        }
                        pending.checks = cache_fresh(runs);
                        if !pending.is_empty() {
                            st.ci_reads.insert(ci_key, pending);
                        }
                        continue;
                    }
                    let status = match pending.status.take() {
                        Some(cached) => Some(cached.into_fetched()),
                        None => {
                            let path = status_path(sha);
                            self.paged(st, run, &item.repo, projects, &path, &|_| false)
                                .await
                        }
                    };
                    let pair_ready =
                        matches!(&runs, Some(Fetched::Fresh { .. } | Fetched::NotModified))
                            && matches!(
                                &status,
                                Some(Fetched::Fresh { .. } | Fetched::NotModified)
                            );
                    if pair_ready {
                        checks.insert(id, (runs, status));
                    } else {
                        // If its partner could not be read this cycle, a 304 cannot be
                        // applied yet. Re-read that half unconditionally with the partner.
                        if matches!(&runs, Some(Fetched::NotModified)) {
                            st.fresh_next.insert(fresh_key(&item.repo, &checks_path));
                        }
                        if matches!(&status, Some(Fetched::NotModified)) {
                            st.fresh_next
                                .insert(fresh_key(&item.repo, &status_path(sha)));
                        }
                        pending.checks = cache_fresh(runs);
                        pending.status = cache_fresh(status);
                        if !pending.is_empty() {
                            st.ci_reads.insert(ci_key, pending);
                        }
                    }
                }
                WorkKind::Reviews(n) => {
                    st.fresh_unless_applied(&item.repo, *n, READ_REVIEWS, &reviews_path(*n));
                    // Oldest first: the newest decisions are on the last page.
                    let got = self
                        .paged(st, run, &item.repo, projects, &reviews_path(*n), &|_| false)
                        .await;
                    reviews.entry(id).or_default().0 = got;
                }
                WorkKind::ReviewComments(n) => {
                    let path = comments_path(*n);
                    st.fresh_unless_applied(&item.repo, *n, READ_COMMENTS, &path);
                    // Newest first: page back until a page reaches what is already posted,
                    // so the cursor moves only once every newer comment is in hand.
                    let cursor = row.map_or(0, |f| f.pr.review_comment_cursor);
                    let reached =
                        move |page: &Vec<ReviewComment>| page.iter().any(|c| c.id <= cursor);
                    let got = self
                        .paged(st, run, &item.repo, projects, &path, &reached)
                        .await;
                    reviews.entry(id).or_default().1 = got;
                }
                WorkKind::Conversation(n) => {
                    let path = conversation_path(*n);
                    st.fresh_unless_applied(&item.repo, *n, READ_CONVERSATION, &path);
                    // Oldest first, every page: the rounds are counted from all of it.
                    let got = self
                        .paged(st, run, &item.repo, projects, &path, &|_| false)
                        .await;
                    reviews.entry(id).or_default().2 = got;
                }
                WorkKind::Finding(fid) => {
                    // Read in full: the answer settles a finding only from its own fresh copy.
                    let path = finding_path(*fid);
                    st.fresh_next.insert(fresh_key(&item.repo, &path));
                    let got = self
                        .send::<ReviewComment>(st, run, &item.repo, projects, &path, true)
                        .await;
                    if got.is_some() {
                        read_findings.entry(id).or_default().insert(*fid);
                    }
                    match got {
                        Some(Some(Fetched::Fresh { body, .. })) => {
                            refreshed.entry(id).or_default().fresh.push(body);
                        }
                        // A `404` while the repo answers otherwise: the comment was deleted.
                        Some(None) if run.ok_repos.contains(&key) => {
                            refreshed.entry(id).or_default().gone.push(*fid);
                        }
                        _ => {}
                    }
                }
                WorkKind::Verdict(n) => match verdicts.iter_mut().find(|(t, _)| *t == task) {
                    Some((_, ns)) => ns.push(*n),
                    None => verdicts.push((task, vec![*n])),
                },
                WorkKind::Files(n) => {
                    let sha = row.and_then(|f| f.pr.head_sha.clone()).filter(|s| hex(s));
                    if let Some(sha) = sha
                        && st.files_applied.get(&pr_key(&item.repo, *n)) != Some(&sha)
                        && let Some((names, cut, hash)) =
                            self.pr_files(st, run, &item.repo, projects, *n, &sha).await
                    {
                        st.diff_hashes
                            .insert(pr_key(&item.repo, *n), (sha.clone(), hash));
                        files.insert(id, (sha, names, cut));
                    }
                }
                _ => {}
            }
            // Cut short by the cap (a further review page): it goes first next cycle.
            if run.report.deferred > deferred {
                let k = work_key(&item);
                match previous {
                    Some(at) => st.serviced.insert(k, at),
                    None => st.serviced.remove(&k),
                };
            }
        }
        // Each PR's round-robin goes on after the last finding of its turn that was read.
        for (id, read) in &read_findings {
            let ids = open.get(id).map_or(&[][..], Vec::as_slice);
            let turn = finding_turn(ids, st.finding_cursor.get(id).copied());
            if let Some(last) = turn.iter().rev().find(|f| read.contains(f)) {
                st.finding_cursor.insert(*id, *last);
            }
        }
        if run.stopped {
            return;
        }
        let by_pr: HashMap<PrId, &InFlight> = in_flight
            .iter()
            .filter_map(|f| pr_id(f).map(|id| (id, f)))
            .collect();
        for (id, pair) in checks {
            let Some(f) = by_pr.get(&id) else {
                continue;
            };
            let Some(w) = repos.get(&f.pr.repo) else {
                continue;
            };
            self.apply_checks(st, run, f, &w.projects, pair).await;
            if run.stopped {
                return;
            }
        }
        for (id, (r, c, i)) in reviews {
            let Some(f) = by_pr.get(&id) else {
                continue;
            };
            let (r_body, r_etag) = split(r);
            let (c_body, c_etag) = split(c);
            let (i_body, i_etag) = split(i);
            if r_body.is_none() && c_body.is_none() && i_body.is_none() {
                continue;
            }
            let author = RepoRef::parse(&f.pr.repo)
                .zip(f.pr.number)
                .and_then(|(repo, n)| st.pr_authors.get(&pr_key(&repo, n)))
                .cloned();
            let applied = self
                .delivery
                .apply_reviews(
                    &f.task,
                    &f.pr,
                    r_body.as_deref(),
                    c_body.as_deref(),
                    i_body.as_deref(),
                    author.as_deref(),
                )
                .await;
            if self.applied(applied) {
                if let (Some(repo), Some(n)) = (RepoRef::parse(&f.pr.repo), f.pr.number) {
                    let key = pr_key(&repo, n);
                    for (read, got) in [
                        (READ_REVIEWS, r_body.is_some()),
                        (READ_COMMENTS, c_body.is_some()),
                        (READ_CONVERSATION, i_body.is_some()),
                    ] {
                        if got {
                            st.reads_applied.insert(applied_key(&key, read));
                        }
                    }
                }
                for (key, etag) in [r_etag, c_etag, i_etag].into_iter().flatten() {
                    self.commit(&key, Some(etag)).await;
                }
            }
        }
        for (id, (sha, names, cut)) in files {
            let Some(f) = by_pr.get(&id) else {
                continue;
            };
            match self
                .delivery
                .apply_pr_files(&f.task, &f.pr, &sha, &names, cut)
                .await
            {
                Ok(true) => {
                    if let (Some(repo), Some(n)) = (RepoRef::parse(&f.pr.repo), f.pr.number) {
                        st.files_applied.insert(pr_key(&repo, n), sha);
                    }
                }
                // The head moved since: read again for the new one.
                Ok(false) => {}
                Err(e) => (self.log)(format!("cannot apply a GitHub result: {e}")),
            }
        }
        // After the reviews: the service re-reads the PR row they may have just moved.
        for ((task, number), reads) in refreshed {
            let Some(f) = by_pr.get(&(task, number)) else {
                continue;
            };
            self.applied(
                self.delivery
                    .apply_finding_reads(&f.task, number, &reads.fresh, &reads.gone)
                    .await,
            );
        }
        // Last: the verdicts read the CI and reviews just applied.
        for (task, numbers) in verdicts {
            if run.stopped {
                return;
            }
            self.verdict(st, run, repos, task, &numbers).await;
        }
    }

    /// `delivery.auto_complete`: reads the review state of `task`'s PRs `numbers` and hands
    /// the whole stack to the delivery service, which completes a claimed task whose every
    /// open PR is clean or reopens a delivering one with new findings on any of them. The
    /// task and its PRs are read again first, and nothing is sent unless the task could
    /// still move and the setting is on. A PR not read (the cap, a failure) leaves a claimed
    /// task pending. Then `delivery.auto_merge`: the gate on the stack's first open PR, and
    /// the merge when it passes (`auto_merge`).
    async fn verdict(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repos: &BTreeMap<String, RepoWork>,
        task: TaskId,
        numbers: &[i64],
    ) {
        let (Ok(Some(t)), Ok(stack)) = (
            self.store.get_task(task).await,
            self.store.task_prs(&[task]).await,
        ) else {
            return;
        };
        let effective =
            match crate::service::settings::effective(&*self.store, Some(t.project_id)).await {
                Ok(e) => e,
                Err(e) => {
                    (self.log)(format!("cannot read settings: {e}"));
                    return;
                }
            };
        let auto = effective.auto_complete();
        let gate = GatePolicy::from_settings(&effective);
        let policy = ReviewPolicy::from_settings(&effective);
        let mut reads: Vec<(crate::domain::TaskPr, Option<Verdict>)> =
            stack.into_iter().map(|p| (p, None)).collect();
        // The PRs read in full, with the state they were read at.
        let mut complete_reads: Vec<(i64, String)> = Vec::new();
        // A review-round mark was written: the rows are read again before the verdict.
        let mut rounds_moved = false;
        for (pr, read) in &mut reads {
            if run.stopped {
                return;
            }
            let Some(n) = pr.number.filter(|n| numbers.contains(n)) else {
                continue;
            };
            let Some(repo) = RepoRef::parse(&pr.repo) else {
                continue;
            };
            let for_merge = gate.on() && merge_wanted(&t, pr, gate.native == "auto");
            if run.skip.contains(&pr.repo)
                || !(verdict_wanted(&t, pr) || rounds_wanted(&t, pr) || for_merge)
            {
                continue;
            }
            if let Some((v, complete)) = self.read_verdict(st, run, repos, &repo, n, &policy).await
            {
                let ready = rounds_ready(&t, pr);
                if ready || for_merge {
                    let mut key = rounds_key(pr);
                    // A delivering task asks for no review rounds, but its reviews still carry
                    // over a branch update with the same diff for the auto-merge gate.
                    let moved = if ready {
                        self.review_round(st, run, &t, pr, &v, &repo).await
                    } else {
                        self.review_diff(st, &t, pr, &v, &repo).await
                    };
                    if moved {
                        rounds_moved = true;
                        // Its own mark is not a reason to read the PR again.
                        if let Ok(fresh) = self.store.task_prs(&[task]).await
                            && let Some(now) = fresh.iter().find(|p| p.url == pr.url)
                        {
                            key = rounds_key(now);
                        }
                    }
                    let at = self.clock.now();
                    if ready {
                        st.rounds_seen.insert((task, n), (key.clone(), at));
                    }
                    if for_merge {
                        st.merge_seen.insert((task, n), (key, at));
                    }
                }
                if complete {
                    complete_reads.push((n, verdict_key(pr)));
                    st.verdict_reads.insert(
                        (task, n),
                        (verdict_read_key(pr), v.clone(), self.clock.now()),
                    );
                }
                *read = Some(v);
            }
        }
        if !auto && !gate.on() {
            return;
        }
        if rounds_moved && let Ok(fresh) = self.store.task_prs(&[task]).await {
            for (pr, _) in &mut reads {
                if let Some(now) = fresh.iter().find(|p| p.url == pr.url) {
                    *pr = now.clone();
                }
            }
        }
        // The PRs read this cycle: `auto_complete_stack` fills the others with cached verdicts,
        // which never reach the auto-merge gate.
        let fresh: Vec<i64> = reads
            .iter()
            .filter(|(_, v)| v.is_some())
            .filter_map(|(p, _)| p.number)
            .collect();
        if auto {
            self.auto_complete_stack(st, &t, &mut reads, complete_reads)
                .await;
        }
        if gate.on() {
            self.auto_merge(run, task, &reads, &fresh, &gate).await;
        }
    }

    /// `delivery.auto_complete` over `t`'s stack as read (`reads`): see `verdict`.
    async fn auto_complete_stack(
        &self,
        st: &mut PollState,
        t: &crate::domain::Task,
        reads: &mut [(crate::domain::TaskPr, Option<Verdict>)],
        complete_reads: Vec<(i64, String)>,
    ) {
        let task = t.id;
        // A claimed task's PRs not read this cycle (the cap) count with their last complete
        // read, while their head, review cursors and mergeable state have not moved since and
        // the read is recent (draft and thread state change without moving any of them).
        if t.status == TaskStatus::Claimed {
            let now = self.clock.now();
            for (pr, read) in reads.iter_mut() {
                let Some(n) = pr.number else {
                    continue;
                };
                if read.is_none() && verdict_wanted(t, pr) {
                    *read = carried_verdict(st.verdict_reads.get(&(task, n)), pr, now);
                }
            }
        }
        if reads.iter().all(|(_, v)| v.is_none()) {
            return;
        }
        match self.delivery.apply_stack_verdict(t, reads).await {
            // A guarded write that lost a race wrote nothing: the same verdict is tried again
            // next cycle, so nothing is remembered.
            Ok(AutoOutcome::Missed) => {}
            Ok(_) => {
                for (n, key) in complete_reads {
                    st.verdicts_seen.insert((task, n), key);
                }
            }
            Err(e) => (self.log)(format!("cannot apply a GitHub result: {e}")),
        }
    }

    /// `delivery.auto_merge` for `task`'s stack as read this cycle (`reads`, in stack order;
    /// `fresh` the numbers read in this cycle, not carried from a cache): runs the gate (`auto_merge::merge_gate`) on the first open PR, stores its blockers for
    /// the task page, and with none claims the head (one attempt per head) and merges it
    /// through `DeliveryService::merge_pr`. A pending async merge is checked instead.
    async fn auto_merge(
        &self,
        run: &mut Run,
        task: TaskId,
        reads: &[(crate::domain::TaskPr, Option<Verdict>)],
        fresh: &[i64],
        gate: &GatePolicy,
    ) {
        // The task as it is now: the stack verdict may just have completed it.
        let Ok(Some(t)) = self.store.get_task(task).await else {
            return;
        };
        let Some(i) = reads
            .iter()
            .position(|(p, _)| p.state == PrState::Open && p.number.is_some())
        else {
            return;
        };
        let (pr, read) = &reads[i];
        let (Some(n), Some(head), Some(repo)) =
            (pr.number, pr.head_sha.as_deref(), RepoRef::parse(&pr.repo))
        else {
            return;
        };
        // Only a read of this cycle counts: GitHub's merge state, the proofs and the threads
        // are never carried.
        let Some(v) = read.as_ref().filter(|_| fresh.contains(&n)) else {
            return;
        };
        if !merge_wanted(&t, pr, gate.native == "auto") {
            return;
        }
        let parent_unmerged = self.parent_unmerged(reads, i, pr).await;
        let mut v = v.clone();
        // GitHub Enterprise Server may not say whether the base requires a merge queue: ask,
        // as the UI merge does, before calling a blocked PR blocked.
        if v.github.merge_queue.is_none()
            && v.github.merge_state.as_deref() == Some("BLOCKED")
            && let Some(base) = pr.base_ref.as_deref()
            && run.left() > 0
        {
            run.report.requests += 1;
            if let Ok(q) = self.client.has_merge_queue(&repo, base).await {
                v.github.merge_queue = Some(q);
            }
        }
        // GitHub's auto-merge needs `axle/gate` required on the base, by either source: the
        // classic rule (in the read, or its REST endpoint when the read cannot see it) or a
        // ruleset. A source Axle cannot read (403, 404) does not confirm it.
        if gate.native == "auto"
            && v.github.gate_required.is_none()
            && pr.ci_state == CiState::Pending
            && v.github.repo.auto_merge_allowed == Some(true)
            && let Some(base) = pr.base_ref.as_deref()
        {
            if run.left() > 0 {
                run.report.requests += 1;
                match self.client.ruleset_requires_gate(&repo, base).await {
                    Ok(true) => v.github.gate_required = Some(true),
                    Ok(false) => {}
                    Err(e) => (self.log)(format!("cannot read {base}'s rulesets: {e}")),
                }
            }
            if v.github.gate_required.is_none() && run.left() > 0 {
                run.report.requests += 1;
                match self.client.protection_requires_gate(&repo, base).await {
                    Ok(true) => v.github.gate_required = Some(true),
                    Ok(false) => {}
                    Err(e) => (self.log)(format!("cannot read {base}'s protection: {e}")),
                }
            }
        }
        let row = match self.store.auto_merge_rows(t.id).await {
            Ok(rows) => rows.into_iter().find(|r| r.url == pr.url),
            Err(e) => {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
                return;
            }
        };
        let actions = row
            .as_ref()
            .map(|r| PrActions::at(r, head))
            .unwrap_or_default();
        let proofs = crate::service::delivery::auto_complete::head_proofs(pr, &v);
        // The receipts the gate counts, for the task page: clean proofs only
        // (`review.source: local` counts no GitHub proof).
        let counted: Vec<AutoMergeReceipt> = if gate.source == "local" {
            Vec::new()
        } else {
            proofs
                .iter()
                .filter(|p| p.clean)
                .map(|p| AutoMergeReceipt {
                    source: p.source.as_str().into(),
                    reviewer: p.reviewer.clone(),
                    sha: p.head_sha.clone(),
                    url: p.url.clone(),
                })
                .collect()
        };
        if let Err(e) = self
            .store
            .set_auto_merge_receipts(t.id, n, Some(&counted))
            .await
        {
            (self.log)(format!("cannot apply a GitHub result: {e}"));
        }
        let input = GateInput {
            pr,
            verdict: &v,
            proofs: &proofs,
            parent_unmerged,
            actions,
        };
        let decision = auto_merge::decide(gate, &input, false);
        let mut blockers = match &decision {
            AutoMergeDecision::Merge => Vec::new(),
            AutoMergeDecision::Blocked(b) => b.clone(),
            // The local reviewer is step 4 of the design: until then the PR waits.
            _ => auto_merge::merge_gate(gate, &input),
        };
        let step = AutoMergeStep {
            task: &t,
            number: n,
            head,
            repo: &repo,
            node_id: v.github.node_id.as_deref(),
            base: pr.base_ref.as_deref().unwrap_or("its base"),
        };
        // GitHub's auto-merge (`delivery.native_auto_merge`): turned off when the head moved
        // or the gate stopped passing, and `axle/gate` says on GitHub's head whether Axle's
        // gate passed for it, so GitHub never merges a head Axle did not check.
        let mut gate_ok = true;
        if gate.native == "auto" {
            let disarm = auto_merge::disarm_reason(&input, &blockers);
            if let Some(why) = &disarm
                && let Some(failed) = self.disarm(run, &step, &input, why).await
            {
                blockers.push(failed);
            }
            let (state, why) =
                auto_merge::gate_status(&decision, &input, &blockers, disarm.as_deref());
            // Arming posts its own success first (`enable_native`).
            if !matches!(decision, AutoMergeDecision::EnableNative(_)) {
                gate_ok = self
                    .post_gate(run, &repo, n, &v.head_sha, state, &why)
                    .await;
            }
        }
        let reasons: Vec<String> = blockers.iter().map(|b| b.reason()).collect();
        if let Err(e) = self
            .store
            .set_auto_merge_blockers(t.id, n, Some(&reasons))
            .await
        {
            (self.log)(format!("cannot apply a GitHub result: {e}"));
        }
        // The mutations act on the PR the gate passed, by its node id from this cycle's read
        // of that PR, guarded by the head it judged (`expectedHeadOid`, and the store's marks
        // only while the PR is open at it); the gate never passes a read of another head.
        let bound = v.head_sha.eq_ignore_ascii_case(head);
        match decision {
            AutoMergeDecision::Merge => {}
            AutoMergeDecision::UpdateBranch(_) | AutoMergeDecision::EnableNative(_) if !bound => {
                return;
            }
            AutoMergeDecision::UpdateBranch(method) => {
                self.update_branch(run, &step, method).await;
                return;
            }
            AutoMergeDecision::EnableNative(method) => {
                self.enable_native(run, &step, method, &blockers).await;
                return;
            }
            AutoMergeDecision::WaitForLocal | AutoMergeDecision::Blocked(_) => return,
        }
        // `axle/gate` may be required: without its success on the head, GitHub would refuse.
        if !gate_ok {
            return;
        }
        let pending = match self.store.pending_pr_merge(t.id).await {
            Ok(p) => p,
            Err(e) => {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
                return;
            }
        };
        // The merge reads the PR again and asks GitHub: with the cap spent, next cycle.
        if run.left() == 0 {
            run.report.deferred += 1;
            return;
        }
        if pending.is_none() {
            match self.store.claim_auto_merge(t.id, n, head).await {
                Ok(true) => {}
                // Tried on this head already (or the PR moved): one attempt per head.
                Ok(false) => return,
                Err(e) => {
                    (self.log)(format!("cannot apply a GitHub result: {e}"));
                    return;
                }
            }
        }
        run.report.requests += 1;
        let receipts = proofs
            .iter()
            .map(|p| {
                format!(
                    "{} ({}) on `{}`",
                    p.reviewer,
                    p.source.as_str(),
                    &p.head_sha[..p.head_sha.len().min(12)]
                )
            })
            .collect();
        let caller = MergeCaller::Auto {
            repo: pr.repo.clone(),
            number: n,
            head_sha: head.to_string(),
            receipts,
            default_method: v.github.repo.viewer_default_merge_method.clone(),
        };
        if let Err(e) = self
            .delivery
            .merge_pr(t.id, Some(&self.client), caller)
            .await
        {
            (self.log)(format!("cannot auto-merge PR #{n}: {e}"));
            // Another PR or head is up now: the next poll gates it; nothing to show on this one.
            if matches!(e, MergeError::Moved) {
                return;
            }
            if let Some(why) = token_denied(&e) {
                self.deny(&step, why).await;
                return;
            }
            let why = vec![format!(
                "Auto-merge was tried on this head and did not merge: {e} Axle tries again \
                 after the next push."
            )];
            if let Err(e) = self
                .store
                .set_auto_merge_blockers(t.id, n, Some(&why))
                .await
            {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
            }
        }
    }

    /// `delivery.update_branch`: asks GitHub once per head to bring `step`'s PR up to date
    /// with its base by `method`. A conflict or refusal is recorded on the head and told to
    /// the task's owner; a refusal of the merge token's rights stops auto-merge for the head.
    async fn update_branch(&self, run: &mut Run, step: &AutoMergeStep<'_>, method: UpdateMethod) {
        if run.left() == 0 {
            run.report.deferred += 1;
            return;
        }
        let (t, n, head) = (step.task, step.number, step.head);
        match self
            .store
            .mark_auto_merge(t.id, n, head, &AutoMergeMark::Update)
            .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
                return;
            }
        }
        run.report.requests += 1;
        let result = match step.node_id {
            Some(id) => self.client.update_branch(step.repo, id, head, method).await,
            None => Err(BranchRefused::Refused),
        };
        let short = &head[..head.len().min(7)];
        let base = crate::mcp::defuse(&step.base.replace('`', ""));
        let (why, subject, body, wake) = match result {
            Ok(()) => {
                self.set_blockers(t.id, n, &[Blocker::Updating]).await;
                self.note(
                    t,
                    format!("PR #{n} updated with {base}"),
                    format!(
                        "PR #{n} was behind `{base}` and ready to auto-merge otherwise, so Axle \
                         asked GitHub to update it at `{short}` ({}). The branch on GitHub has \
                         a new head: fetch it before you push again.",
                        if method == UpdateMethod::Rebase {
                            "rebased onto the base"
                        } else {
                            "the base merged in"
                        }
                    ),
                    false,
                    None,
                )
                .await;
                return;
            }
            Err(BranchRefused::Denied(why)) => {
                self.mark(step, AutoMergeMark::UpdateFailed(why.into()))
                    .await;
                self.deny(step, why.into()).await;
                return;
            }
            // A push in between: the new head gets its own attempt.
            Err(BranchRefused::HeadMoved) => return,
            Err(BranchRefused::Conflict) => (
                BranchRefused::Conflict.to_string(),
                format!("PR #{n} conflicts with {base}"),
                format!(
                    "Auto-merge asked GitHub to update PR #{n} with `{base}` at `{short}`, and it \
                     conflicts. Rebase it onto `{base}` (never merge `{base}` in), resolve the \
                     conflicts, then push."
                ),
                Some(WakeTrigger::PrConflict),
            ),
            Err(e) => (
                e.to_string(),
                format!("PR #{n} could not be updated with {base}"),
                format!(
                    "Auto-merge asked GitHub to update PR #{n} with `{base}` at `{short}`, and \
                     GitHub did not: {e}. Rebase it onto `{base}` yourself and push; Axle tries \
                     again on the new head."
                ),
                None,
            ),
        };
        if self
            .mark(step, AutoMergeMark::UpdateFailed(why.clone()))
            .await
        {
            self.set_blockers(t.id, n, &[Blocker::UpdateFailed(why)])
                .await;
            self.note(t, subject, body, true, wake).await;
        }
    }

    /// `delivery.native_auto_merge`: turns GitHub's own auto-merge on once per head with
    /// `method`, so GitHub merges the PR when its required checks pass. A refusal leaves the
    /// merge to Axle (or, for the merge token's rights, stops auto-merge for the head).
    /// `blockers`: what holds the PR now (the checks), shown with GitHub's auto-merge.
    async fn enable_native(
        &self,
        run: &mut Run,
        step: &AutoMergeStep<'_>,
        method: MergeMethod,
        blockers: &[Blocker],
    ) {
        if run.left() == 0 {
            run.report.deferred += 1;
            return;
        }
        let (t, n, head) = (step.task, step.number, step.head);
        match self
            .store
            .mark_auto_merge(t.id, n, head, &AutoMergeMark::Native)
            .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
                return;
            }
        }
        run.report.requests += 1;
        // `axle/gate` success on this head first: the base requires it, so GitHub's auto-merge
        // can merge this head and no later one Axle has not checked.
        let posted = self
            .client
            .post_gate_status(
                step.repo,
                head,
                "success",
                "Axle's auto-merge gate passed for this head.",
            )
            .await;
        let result = match (posted, step.node_id) {
            (Err(e), _) => Err(e),
            (Ok(()), Some(id)) => {
                self.remember_gate(step.repo, n, head, "success");
                self.client
                    .enable_auto_merge(step.repo, id, head, method)
                    .await
            }
            (Ok(()), None) => Err(BranchRefused::Refused),
        };
        let short = &head[..head.len().min(7)];
        match result {
            Ok(()) => {
                let mut now = blockers.to_vec();
                now.push(Blocker::NativeOn);
                self.set_blockers(t.id, n, &now).await;
                self.note(
                    t,
                    format!("PR #{n}: GitHub's auto-merge is on"),
                    format!(
                        "PR #{n} is ready except for required checks still running, so Axle \
                         turned on GitHub's auto-merge ({}) at `{short}` and set `axle/gate` \
                         to success there: GitHub merges it once they pass. A later push \
                         does not necessarily turn GitHub's auto-merge off (a push by a \
                         writer leaves it on), but the new head has no `axle/gate` success, \
                         which the base requires, and Axle turns auto-merge off when it sees \
                         the new head.",
                        method.as_str()
                    ),
                    false,
                    None,
                )
                .await;
            }
            Err(BranchRefused::Denied(why)) => {
                self.mark(step, AutoMergeMark::NativeFailed(why.into()))
                    .await;
                self.deny(step, why.into()).await;
            }
            Err(e) => {
                (self.log)(format!(
                    "cannot turn on GitHub's auto-merge for PR #{n}: {e}"
                ));
                self.mark(step, AutoMergeMark::NativeFailed(e.to_string()))
                    .await;
            }
        }
    }

    /// Turns off GitHub's auto-merge, which Axle turned on for an earlier check of `step`'s
    /// PR (`input.actions.armed`), because of `why`: recorded on the armed head and told in
    /// the thread. The blocker to show when GitHub refused (it is tried again next poll).
    async fn disarm(
        &self,
        run: &mut Run,
        step: &AutoMergeStep<'_>,
        input: &GateInput<'_>,
        why: &str,
    ) -> Option<Blocker> {
        let armed = input.actions.armed.as_deref()?;
        let n = step.number;
        if run.left() == 0 {
            run.report.deferred += 1;
            return Some(Blocker::NativeStillOn(
                "the poller's request budget is spent".into(),
            ));
        }
        run.report.requests += 1;
        let result = match step.node_id {
            Some(id) => self.client.disable_auto_merge(step.repo, id).await,
            None => Err(BranchRefused::Refused),
        };
        if let Err(e) = result {
            (self.log)(format!(
                "cannot turn off GitHub's auto-merge for PR #{n}: {e}"
            ));
            return Some(Blocker::NativeStillOn(e.to_string()));
        }
        let off = AutoMergeMark::NativeFailed(format!("turned off: {why}"));
        if let Err(e) = self
            .store
            .mark_auto_merge(step.task.id, n, armed, &off)
            .await
        {
            (self.log)(format!("cannot apply a GitHub result: {e}"));
        }
        self.note(
            step.task,
            format!("PR #{n}: GitHub's auto-merge turned off"),
            format!(
                "Axle turned off GitHub's auto-merge for PR #{n}, which it had turned on at \
                 `{}`: {why}. Axle checks the PR again and merges it when its gate passes.",
                &armed[..armed.len().min(7)]
            ),
            false,
            None,
        )
        .await;
        None
    }

    /// Posts `axle/gate` = `state` with `why` on PR `n`'s head `sha`, unless the same state
    /// was already posted there. Whether `axle/gate` now says `state` on it.
    async fn post_gate(
        &self,
        run: &mut Run,
        repo: &RepoRef,
        n: i64,
        sha: &str,
        state: &'static str,
        why: &str,
    ) -> bool {
        let key = format!("{repo}#{n}");
        let same = self
            .gate_posted
            .lock()
            .expect("gate lock")
            .get(&key)
            .is_some_and(|(h, s)| h.eq_ignore_ascii_case(sha) && *s == state);
        if same {
            return true;
        }
        if run.left() == 0 {
            run.report.deferred += 1;
            return false;
        }
        run.report.requests += 1;
        match self.client.post_gate_status(repo, sha, state, why).await {
            Ok(()) => {
                self.remember_gate(repo, n, sha, state);
                true
            }
            Err(e) => {
                (self.log)(format!("cannot set axle/gate on PR #{n}: {e}"));
                false
            }
        }
    }

    fn remember_gate(&self, repo: &RepoRef, n: i64, sha: &str, state: &'static str) {
        self.gate_posted
            .lock()
            .expect("gate lock")
            .insert(format!("{repo}#{n}"), (sha.to_ascii_lowercase(), state));
    }

    /// The merge token was refused on `step`'s head: recorded once per head (Axle stops
    /// trying it), shown as the PR's blocker and told to the task's owner.
    async fn deny(&self, step: &AutoMergeStep<'_>, why: String) {
        let (t, n) = (step.task, step.number);
        if !self.mark(step, AutoMergeMark::Denied(why.clone())).await {
            return;
        }
        self.set_blockers(t.id, n, &[Blocker::TokenRights(why.clone())])
            .await;
        self.note(
            t,
            format!("PR #{n}: Axle's merge token can't merge here"),
            format!(
                "Auto-merge stopped for PR #{n} at `{}`: Axle's merge token can't merge here: \
                 {why}. Merge it yourself, or give the token the rights it needs (Contents: \
                 write, and a place in the branch's push and merge rules); Axle tries again \
                 after the next push.",
                &step.head[..step.head.len().min(7)]
            ),
            true,
            None,
        )
        .await;
    }

    /// `Store::mark_auto_merge` on `step`'s head; whether it was written.
    async fn mark(&self, step: &AutoMergeStep<'_>, mark: AutoMergeMark) -> bool {
        match self
            .store
            .mark_auto_merge(step.task.id, step.number, step.head, &mark)
            .await
        {
            Ok(w) => w,
            Err(e) => {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
                false
            }
        }
    }

    async fn set_blockers(&self, task: TaskId, number: i64, blockers: &[Blocker]) {
        let reasons: Vec<String> = blockers.iter().map(|b| b.reason()).collect();
        if let Err(e) = self
            .store
            .set_auto_merge_blockers(task, number, Some(&reasons))
            .await
        {
            (self.log)(format!("cannot apply a GitHub result: {e}"));
        }
    }

    async fn note(
        &self,
        t: &crate::domain::Task,
        subject: String,
        body: String,
        high: bool,
        wake: Option<WakeTrigger>,
    ) {
        if let Err(e) = self
            .delivery
            .auto_merge_note(t, subject, body, high, wake)
            .await
        {
            (self.log)(format!("cannot apply a GitHub result: {e}"));
        }
    }

    /// The stack parent of `pr` (at `i` in `reads`) that has not merged yet: an earlier PR of
    /// the task still open, or the other task's PR it is stacked on. `None`: none.
    async fn parent_unmerged(
        &self,
        reads: &[(crate::domain::TaskPr, Option<Verdict>)],
        i: usize,
        pr: &crate::domain::TaskPr,
    ) -> Option<Option<i64>> {
        if let Some((p, _)) = reads[..i]
            .iter()
            .rev()
            .find(|(p, _)| p.state == PrState::Open)
        {
            return Some(p.number);
        }
        let (parent_task, parent_number) = pr.stacked_on?;
        match self.store.task_prs(&[parent_task]).await {
            Ok(prs) => prs
                .iter()
                .find(|p| p.number == Some(parent_number))
                .filter(|p| p.state != PrState::Merged)
                .map(|_| Some(parent_number)),
            // Unknown is not merged.
            Err(_) => Some(Some(parent_number)),
        }
    }

    /// The patch-hash marks of a PR whose task asks for no review rounds (a delivering task
    /// under `delivery.auto_merge`): records a reviewed head's hash, or carries the reviews
    /// over to a head with the same patch (`review_rounds::decide_diff`). Whether a mark was
    /// written.
    async fn review_diff(
        &self,
        st: &PollState,
        task: &crate::domain::Task,
        pr: &crate::domain::TaskPr,
        v: &Verdict,
        repo: &RepoRef,
    ) -> bool {
        let (Some(n), Some(head)) = (pr.number, pr.head_sha.as_deref()) else {
            return false;
        };
        let hashed = st
            .diff_hashes
            .get(&pr_key(repo, n))
            .filter(|(h, _)| h.eq_ignore_ascii_case(head))
            .and_then(|(_, hash)| hash.clone());
        let Some(hash) = hashed else {
            return false;
        };
        let write = match review_rounds::decide_diff(pr, v) {
            RoundAction::RecordDiff => true,
            RoundAction::Carry => pr.review_marks.diff_hash.as_deref() == Some(hash.as_str()),
            _ => false,
        };
        write && self.applied_true(self.delivery.set_review_diff(task, pr, head, &hash).await)
    }

    /// The next review round of `task`'s PR `pr` by `v`, its review state just read
    /// (`review_rounds::decide`): records a reviewed head's patch hash, carries the last
    /// review forward to a rebase-only head, requests the round (one comment under the cap)
    /// or, without a merge token, tells the owner's agent to; at the cap, posts the cap note
    /// once. Whether a mark was written.
    async fn review_round(
        &self,
        st: &mut PollState,
        run: &mut Run,
        task: &crate::domain::Task,
        pr: &crate::domain::TaskPr,
        v: &Verdict,
        repo: &RepoRef,
    ) -> bool {
        let (Some(n), Some(head)) = (pr.number, pr.head_sha.as_deref()) else {
            return false;
        };
        let max =
            match crate::service::settings::effective(&*self.store, Some(task.project_id)).await {
                Ok(e) => e.review_max_rounds(),
                Err(e) => {
                    (self.log)(format!("cannot read settings: {e}"));
                    return false;
                }
            };
        // The head's patch hash, once its changed files were read (`None` inside: cut short).
        let hashed = st
            .diff_hashes
            .get(&pr_key(repo, n))
            .filter(|(h, _)| h.eq_ignore_ascii_case(head))
            .map(|(_, hash)| hash.clone());
        match decide(pr, v, max) {
            RoundAction::Nothing => false,
            RoundAction::RecordDiff => match hashed {
                Some(Some(hash)) => {
                    self.applied_true(self.delivery.set_review_diff(task, pr, head, &hash).await)
                }
                _ => false,
            },
            RoundAction::Carry => match (hashed, pr.review_marks.diff_hash.as_deref()) {
                (Some(Some(hash)), Some(stored)) if hash == stored => {
                    self.applied_true(self.delivery.set_review_diff(task, pr, head, &hash).await)
                }
                _ => false,
            },
            RoundAction::Cap { rounds } => {
                // Wait for the head's changed files: a rebase-only push may carry the last
                // review forward, and the cap is final.
                if hashed.is_none() {
                    return false;
                }
                // A rebase-only push carries the last review forward; nothing is due.
                if let (Some(Some(hash)), Some(stored)) =
                    (&hashed, pr.review_marks.diff_hash.as_deref())
                    && hash == stored
                {
                    return self
                        .applied_true(self.delivery.set_review_diff(task, pr, head, hash).await);
                }
                // The stop holds with or without a write token: never auto-complete.
                let reached = !pr.review_marks.cap_reached
                    && self.applied_true(self.delivery.reach_review_cap(task, pr).await);
                if v.cap_marker {
                    return self.applied_true(
                        self.delivery
                            .note_review_cap(None, task, pr, rounds, max)
                            .await,
                    ) || reached;
                }
                // Without a merge token the Needs you review-cap card says it.
                if !self.client.can_merge(repo).await {
                    return reached;
                }
                if run.left() == 0 {
                    run.report.deferred += 1;
                    return reached;
                }
                run.report.requests += 1;
                self.applied_true(
                    self.delivery
                        .note_review_cap(Some(&self.client), task, pr, rounds, max)
                        .await,
                ) || reached
            }
            RoundAction::Request { rounds } => {
                // Wait for the head's changed files: a rebase-only push asks for nothing.
                let Some(hash) = hashed else {
                    return false;
                };
                if let (Some(hash), Some(stored)) = (&hash, pr.review_marks.diff_hash.as_deref())
                    && hash == stored
                {
                    return self
                        .applied_true(self.delivery.set_review_diff(task, pr, head, hash).await);
                }
                if !self.client.can_merge(repo).await {
                    return self.applied_true(
                        self.delivery
                            .review_round_wanted(task, pr, head, rounds, max)
                            .await,
                    );
                }
                if run.left() == 0 {
                    run.report.deferred += 1;
                    return false;
                }
                run.report.requests += 1;
                match self
                    .delivery
                    .request_round(&self.client, task, pr, head, rounds)
                    .await
                {
                    Ok(Requested::Posted) => true,
                    Ok(Requested::Lost) => false,
                    Ok(Requested::Failed(e)) => {
                        (self.log)(format!("cannot request a review round on PR #{n}: {e}"));
                        false
                    }
                    Err(e) => {
                        (self.log)(format!("cannot apply a GitHub result: {e}"));
                        false
                    }
                }
            }
        }
    }

    /// `applied` for a write that says whether it changed anything.
    fn applied_true(&self, r: Result<bool, crate::service::delivery::DeliveryError>) -> bool {
        match r {
            Ok(changed) => changed,
            Err(e) => {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
                false
            }
        }
    }

    /// One PR's review state over GraphQL, with whether every review thread was read. A
    /// GraphQL failure skips only this read (a `404` never marks the repo as inaccessible);
    /// a rejected token or a rate limit stops the cycle as for any request.
    async fn read_verdict(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repos: &BTreeMap<String, RepoWork>,
        repo: &RepoRef,
        n: i64,
        policy: &ReviewPolicy,
    ) -> Option<(Verdict, bool)> {
        if run.left() == 0 {
            run.report.deferred += 1;
            return None;
        }
        run.report.requests += 1;
        let mut gql = match self.client.pr_review_state(repo, n).await {
            Ok(Some(gql)) => gql,
            Ok(None) => return None,
            Err(e) => {
                self.graphql_failed(st, run, repos, repo, e).await;
                return None;
            }
        };
        run.ok_repos.insert(repo.to_string());
        // Every review thread, page by page under the cap (a new finding can be on any
        // page), up to `MAX_THREAD_PAGES`. A read cut short is applied as it stands (it can
        // never look clean) and tried again next cycle.
        let mut pages = 1;
        let mut complete = true;
        while gql.review_threads.page_info.has_next_page {
            let Some(after) = gql.review_threads.page_info.end_cursor.clone() else {
                break;
            };
            if pages >= MAX_THREAD_PAGES || run.left() == 0 {
                complete = false;
                if run.left() == 0 {
                    run.report.deferred += 1;
                }
                break;
            }
            run.report.requests += 1;
            pages += 1;
            match self.client.pr_review_threads(repo, n, &after).await {
                Ok(Some(more)) => {
                    gql.review_threads.nodes.extend(more.nodes);
                    gql.review_threads.page_info = more.page_info;
                    gql.review_threads.total_count = more.total_count;
                }
                Ok(None) => {
                    complete = false;
                    break;
                }
                Err(e) => {
                    self.graphql_failed(st, run, repos, repo, e).await;
                    complete = false;
                    break;
                }
            }
        }
        Some((verdict_with(&gql, policy), complete))
    }

    /// A failed GraphQL read: a `404` or an answer Axle cannot read skips only this read (it
    /// never marks the repo as inaccessible); a rejected token or a rate limit goes through
    /// `on_error` as for any request.
    async fn graphql_failed(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repos: &BTreeMap<String, RepoWork>,
        repo: &RepoRef,
        e: GhError,
    ) {
        if matches!(
            e,
            GhError::NotFound | GhError::Decode | GhError::Unexpected(_)
        ) {
            (self.log)(format!("cannot read review threads: {e}"));
            return;
        }
        let key = repo.to_string();
        let projects = repos.get(&key).map_or(&[][..], |w| &w.projects[..]);
        match self.on_error(st, repo, projects, e).await {
            Flow::Stop => run.stopped = true,
            Flow::SkipRepo => {
                run.skip.insert(key.clone());
                run.ok_repos.remove(&key);
            }
            Flow::Next => {}
        }
    }

    /// CI needs both halves. When one changed and the other answered `304`, the unchanged
    /// half is read again in full, as one more request under the cycle's cap; with the cap
    /// spent, it is read in full next cycle instead (and nothing is applied now).
    async fn apply_checks(
        &self,
        st: &mut PollState,
        run: &mut Run,
        f: &InFlight,
        projects: &[ProjectId],
        pair: (Option<Fetched<CheckRuns>>, Option<Fetched<CombinedStatus>>),
    ) {
        let (Some(runs), Some(status)) = pair else {
            return;
        };
        if matches!(
            (&runs, &status),
            (Fetched::NotModified, Fetched::NotModified)
        ) {
            return;
        }
        let Some(repo) = RepoRef::parse(&f.pr.repo) else {
            return;
        };
        let Some(sha) = f.pr.head_sha.clone() else {
            return;
        };
        let runs = match runs {
            Fetched::NotModified => {
                self.refetch(st, run, &repo, projects, &checks_path(&sha))
                    .await
            }
            fresh => Some(fresh),
        };
        let status = match status {
            Fetched::NotModified => {
                self.refetch(st, run, &repo, projects, &status_path(&sha))
                    .await
            }
            fresh => Some(fresh),
        };
        let (
            Some(Fetched::Fresh {
                body: runs,
                etag: e1,
                key: k1,
                ..
            }),
            Some(Fetched::Fresh {
                body: status,
                etag: e2,
                key: k2,
                ..
            }),
        ) = (runs, status)
        else {
            return;
        };
        let (state, failing) = ci_state(&runs, &status);
        let applied = self
            .delivery
            .apply_ci(&f.task, &f.pr, &sha, state, failing)
            .await;
        if self.applied(applied) {
            if let Some(n) = f.pr.number {
                st.ci_applied.insert(pr_key(&repo, n), sha);
            }
            self.commit(&k1, e1).await;
            self.commit(&k2, e2).await;
        }
    }

    /// Every page of `path` (GitHub's `Link: rel="next"`), merged, stopping early once
    /// `enough` holds for a page read. Each page passes the budget gate; when the cap runs
    /// out part way, the accumulated pages and next page stay in `PollState` for the next
    /// cycle. A full first page keeps no ETag: its `304` would say nothing of later pages,
    /// where new entries can land.
    async fn paged<T: Pages>(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repo: &RepoRef,
        projects: &[ProjectId],
        path: &str,
        enough: &(dyn Fn(&T) -> bool + Sync),
    ) -> Option<Fetched<T>> {
        let cache_key = fresh_key(repo, path);
        let resumed = st
            .partial_pages
            .remove(&cache_key)
            .and_then(|p| T::from_partial(p.body).map(|body| (body, p.etag, p.key, p.next_page)));
        let (mut body, mut etag, key, mut next_page) = match resumed {
            Some((body, etag, key, page)) => (body, etag, key, Some(page)),
            None => {
                let got = self.request::<T>(st, run, repo, projects, path).await?;
                let Fetched::Fresh {
                    body,
                    etag,
                    key,
                    next_page,
                } = got
                else {
                    return Some(got);
                };
                (body, etag, key, next_page)
            }
        };
        if next_page.is_some() || body.entries() >= PAGE {
            etag = None;
        }
        if enough(&body) {
            next_page = None;
        }
        while let Some(page) = next_page {
            if run.left() == 0 {
                run.report.deferred += 1;
                remember_partial_pages(st, &cache_key, &body, page, &etag, &key);
                return None;
            }
            let got = self
                .request::<T>(st, run, repo, projects, &format!("{path}&page={page}"))
                .await;
            let Some(Fetched::Fresh {
                body: more,
                next_page: after,
                ..
            }) = got
            else {
                remember_partial_pages(st, &cache_key, &body, page, &etag, &key);
                return None;
            };
            let stop = enough(&more);
            body.append(more);
            next_page = after.filter(|p| *p > page && !stop);
        }
        st.partial_pages.remove(&cache_key);
        Some(Fetched::Fresh {
            body,
            etag,
            key,
            next_page: None,
        })
    }

    /// `paged` without `If-None-Match` on its first page, within the cycle's cap; a `304`
    /// (none is expected) gives `None`.
    async fn refetch<T: Pages>(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repo: &RepoRef,
        projects: &[ProjectId],
        path: &str,
    ) -> Option<Fetched<T>> {
        st.fresh_next.insert(fresh_key(repo, path));
        match self
            .paged::<T>(st, run, repo, projects, path, &|_| false)
            .await?
        {
            Fetched::NotModified => None,
            fresh => Some(fresh),
        }
    }

    /// The changed files of PR `n` at `sha` (a renamed file names its old path too), page by
    /// page, each page under the cycle's cap, at most `MAX_PR_FILES` names; `true` with them
    /// when the list was cut there. Read in full: it is read only for a head not applied yet.
    /// `None` when a page fails or answers `404` (only this read is skipped, from page 1 next
    /// time), or the cap runs out part way: the pages read so far are kept for this head
    /// (`PollState::files_partial`) and the next cycle goes on from the next page, so a list
    /// longer than one cycle's cap still completes.
    async fn pr_files(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repo: &RepoRef,
        projects: &[ProjectId],
        n: i64,
        sha: &str,
    ) -> Option<(Vec<String>, bool, Option<String>)> {
        let base = files_path(n);
        let key = pr_key(repo, n);
        // Progress kept for another head says nothing of this one.
        let (mut names, mut digests, mut page) = match st.files_partial.remove(&key) {
            Some(p) if p.sha == sha => (p.names, p.digests, Some(p.next_page)),
            _ => (Vec::new(), Vec::new(), None),
        };
        loop {
            let path = match page {
                None => base.clone(),
                Some(p) => format!("{base}&page={p}"),
            };
            if run.left() == 0 {
                // The cap ran out part way: go on from this page next cycle.
                if let Some(p) = page {
                    st.files_partial.insert(
                        key,
                        FilesPartial {
                            sha: sha.to_string(),
                            names,
                            digests,
                            next_page: p,
                        },
                    );
                }
                run.report.deferred += 1;
                return None;
            }
            st.fresh_next.insert(fresh_key(repo, &path));
            let Some(Some(Fetched::Fresh {
                body, next_page, ..
            })) = self
                .send::<Vec<PrFile>>(st, run, repo, projects, &path, true)
                .await
            else {
                return None;
            };
            for f in body {
                digests.push(review_rounds::file_digest(&f));
                names.push(f.filename);
                names.extend(f.previous_filename);
            }
            let more = next_page.filter(|p| page.is_none_or(|c| *p > c));
            if names.len() > MAX_PR_FILES || (names.len() == MAX_PR_FILES && more.is_some()) {
                names.truncate(MAX_PR_FILES);
                return Some((names, true, None));
            }
            match more {
                Some(p) => page = Some(p),
                None => {
                    return Some((names, false, review_rounds::patch_hash(&digests)));
                }
            }
        }
    }

    /// The stored open findings of each open linked PR in `in_flight`, by PR (a read
    /// failure is logged and reads as none).
    async fn open_findings(&self, in_flight: &[InFlight]) -> HashMap<PrId, Vec<i64>> {
        let mut open = HashMap::new();
        let mut by_task: HashMap<TaskId, Vec<crate::domain::ReviewFinding>> = HashMap::new();
        for f in in_flight.iter().filter(|f| f.pr.state == PrState::Open) {
            let Some(id) = pr_id(f) else {
                continue;
            };
            let found = match by_task.entry(f.task.id) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    match self.store.review_findings(f.task.id).await {
                        Ok(found) => e.insert(found),
                        Err(err) => {
                            (self.log)(format!("cannot read review findings: {err}"));
                            continue;
                        }
                    }
                }
            };
            let ids: Vec<i64> = found
                .iter()
                .filter(|x| x.state == FindingState::Open && x.number == id.1)
                .map(|x| x.comment_id)
                .collect();
            if !ids.is_empty() {
                open.insert(id, ids);
            }
        }
        open
    }

    /// The projects of `in_flight` with `delivery.auto_complete` on (a read failure is logged
    /// and reads as off).
    /// The projects in flight with `delivery.auto_complete` on, and those with
    /// `delivery.auto_merge` other than `off`.
    async fn auto_projects(&self, in_flight: &[InFlight]) -> (HashSet<ProjectId>, MergeProjects) {
        let mut on = HashSet::new();
        let mut merge = HashMap::new();
        let mut seen = HashSet::new();
        for f in in_flight {
            if !seen.insert(f.task.project_id) {
                continue;
            }
            match crate::service::settings::effective(&*self.store, Some(f.task.project_id)).await {
                Ok(e) => {
                    if e.auto_complete() {
                        on.insert(f.task.project_id);
                    }
                    if e.auto_merge() != "off" {
                        merge.insert(f.task.project_id, e.native_auto_merge() == "auto");
                    }
                }
                Err(e) => (self.log)(format!("cannot read settings: {e}")),
            }
        }
        (on, merge)
    }

    async fn in_flight(&self) -> Vec<InFlight> {
        match self.store.delivery_in_flight().await {
            Ok(v) => v,
            Err(e) => {
                (self.log)(format!("cannot read tasks in flight: {e}"));
                Vec::new()
            }
        }
    }

    /// Persist cross-task stack parents from the pull list and the rows just refreshed in
    /// phase one. In-task stacks remain derived from their task's own ordered PR list.
    async fn sync_stack_parents(
        &self,
        repo: &RepoRef,
        pulls: &[PullRequest],
    ) -> Result<(), crate::store::StoreError> {
        let rows = self.store.delivery_in_flight().await?;
        for child in rows.iter().filter(|f| f.pr.repo == repo.to_string()) {
            let child_number = child.pr.number;
            let Some(pull) = pulls.iter().find(|pull| Some(pull.number) == child_number) else {
                // A list page is only a partial view; absence says nothing about this PR.
                continue;
            };
            if pull.merged_at.is_some() {
                // A merged child keeps its stack record: merged into its parent's branch, it
                // follows that parent to the default branch (`landing`).
                continue;
            }
            let parent = if pull.state == "open" {
                rows.iter().find(|candidate| {
                    candidate.pr.repo == child.pr.repo
                        && candidate.task.id != child.task.id
                        && candidate.pr.state == PrState::Open
                        && !matches!(
                            candidate.task.status,
                            TaskStatus::Done | TaskStatus::Cancelled
                        )
                        && candidate.pr.head_ref.as_deref() == Some(pull.base.ref_.as_str())
                        && candidate.pr.number != child_number
                })
            } else {
                None
            };

            if let (Some(_), Some(parent)) = (child_number, parent) {
                let Some(parent_number) = parent.pr.number else {
                    self.store.clear_pr_stack_parent(&child.pr.url).await?;
                    continue;
                };
                self.store
                    .set_pr_stack_parent(&child.pr.url, parent.task.id, parent_number)
                    .await?;
            } else {
                self.store.clear_pr_stack_parent(&child.pr.url).await?;
            }
        }
        Ok(())
    }

    /// Compare changed parent heads only when the old snapshot has known open children. A
    /// single claimed cursor on the deepest child makes repeated list reads idempotent.
    async fn notify_rewritten_stacks(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repo: &RepoRef,
        projects: &[ProjectId],
        pulls: &[PullRequest],
        previous: &[InFlight],
    ) -> Result<bool, crate::service::delivery::DeliveryError> {
        let mut complete = true;
        for parent in previous.iter().filter(|f| {
            f.pr.repo == repo.to_string()
                && f.pr.state == PrState::Open
                && f.pr.head_sha.is_some()
                && f.pr.head_ref.is_some()
        }) {
            let (Some(number), Some(old_head), Some(parent_ref)) = (
                parent.pr.number,
                parent.pr.head_sha.as_deref(),
                parent.pr.head_ref.as_deref(),
            ) else {
                continue;
            };
            let Some(updated) = pulls.iter().find(|p| p.number == number) else {
                continue;
            };
            if updated.state != "open" || updated.head.sha == old_head {
                continue;
            }
            let children = stack_descendants(previous, parent, parent_ref);
            if children.is_empty() {
                continue;
            }
            let compare_path = format!("/compare/{old_head}...{}", updated.head.sha);
            st.fresh_next.insert(fresh_key(repo, &compare_path));
            let comparison = match self
                .request::<crate::delivery::github::api::CompareResult>(
                    st,
                    run,
                    repo,
                    projects,
                    &compare_path,
                )
                .await
            {
                Some(Fetched::Fresh { body, .. }) => body,
                Some(Fetched::NotModified) | None => {
                    complete = false;
                    continue;
                }
            };
            if comparison.status == "ahead" && comparison.behind_by == 0 {
                continue;
            }
            let leaves = children
                .iter()
                .copied()
                .filter(|child| {
                    !children.iter().any(|candidate| {
                        candidate.pr.url != child.pr.url
                            && child.pr.head_ref.as_deref().is_some_and(|head_ref| {
                                candidate.pr.base_ref.as_deref() == Some(head_ref)
                            })
                    })
                })
                .collect::<Vec<_>>();
            for leaf in leaves {
                if leaf.pr.restack_sha.as_deref() == Some(updated.head.sha.as_str()) {
                    continue;
                }
                let current_stack = self.store.task_prs(&[leaf.task.id]).await?;
                if current_stack.iter().any(|pr| {
                    pr.url == leaf.pr.url
                        && pr.restack_sha.as_deref() == Some(updated.head.sha.as_str())
                }) {
                    continue;
                }
                let chain = stack_chain(previous, parent, parent_ref, leaf);
                let covered_children = chain.iter().skip(1).copied().collect::<HashSet<_>>();
                let markers = children
                    .iter()
                    .filter(|child| {
                        child
                            .pr
                            .number
                            .is_some_and(|number| covered_children.contains(&number))
                    })
                    .filter_map(|child| {
                        let child_number = child.pr.number?;
                        let immediate_parent = previous.iter().find(|candidate| {
                            candidate.pr.repo == child.pr.repo
                                && candidate.pr.state == PrState::Open
                                && candidate.pr.head_ref.as_deref() == child.pr.base_ref.as_deref()
                        })?;
                        let parent_number = immediate_parent.pr.number?;
                        let parent_ref = immediate_parent.pr.head_ref.as_deref()?;
                        let old_parent_tip = immediate_parent.pr.head_sha.as_deref()?;
                        let new_parent_tip = pulls
                            .iter()
                            .find(|pull| Some(pull.number) == Some(parent_number))
                            .map_or(old_parent_tip, |pull| pull.head.sha.as_str());
                        Some(crate::service::delivery::github::RestackMarker {
                            task_id: child.task.id,
                            child_number,
                            parent_number,
                            parent_ref: parent_ref.to_string(),
                            old_parent_tip: old_parent_tip.to_string(),
                            new_parent_tip: new_parent_tip.to_string(),
                            rewrite_parent_number: number,
                            rewrite_parent_tip: updated.head.sha.clone(),
                        })
                    })
                    .collect::<Vec<_>>();
                let Some(parent_ref) = parent.pr.head_ref.as_deref() else {
                    continue;
                };
                self.delivery
                    .notify_restack(
                        &leaf.task,
                        number,
                        parent_ref,
                        old_head,
                        &updated.head.sha,
                        &chain,
                        &markers,
                    )
                    .await?;
                // A busy or unwakeable owner leaves this leaf eligible for a later poll;
                // only a durable stable-ID event publication advances its cursor.
                let woke = self
                    .delivery
                    .wake_restack_owner(&leaf.task, &updated.head.sha)
                    .await?;
                if !woke {
                    complete = false;
                    continue;
                }
                let claimed = self
                    .store
                    .claim_restack(&leaf.pr.url, &updated.head.sha)
                    .await?;
                if !claimed {
                    continue;
                }
            }
        }
        Ok(complete)
    }

    /// A merged parent can leave children pointed at a branch GitHub is about to delete.
    /// Patch each still-stacked open child once, or leave a pasteable command in its task.
    async fn retarget_merged_children(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repo: &RepoRef,
        projects: &[ProjectId],
        pulls: &[PullRequest],
        previous: &[InFlight],
    ) -> Result<
        (bool, HashMap<i64, PullRequest>, HashSet<i64>),
        crate::service::delivery::DeliveryError,
    > {
        let mut complete = true;
        let mut refreshed_children = HashMap::new();
        let mut detached_children = HashSet::new();
        let merged_parent_refs = previous
            .iter()
            .filter(|parent| parent.pr.repo == repo.to_string() && parent.pr.state == PrState::Open)
            .filter_map(|parent| {
                let (Some(number), Some(parent_ref)) =
                    (parent.pr.number, parent.pr.head_ref.as_deref())
                else {
                    return None;
                };
                pulls
                    .iter()
                    .any(|pull| {
                        pull.number == number
                            && pull.merged_at.is_some()
                            && pull.head.ref_ == parent_ref
                    })
                    .then(|| parent_ref.to_owned())
            })
            .collect::<Vec<_>>();
        let mut child_reads_remaining = merged_parent_refs
            .iter()
            .map(|parent_ref| {
                previous
                    .iter()
                    .filter(|child| {
                        child.pr.repo == repo.to_string()
                            && child.pr.state == PrState::Open
                            && child.pr.number.is_some()
                            && child.pr.base_ref.as_deref() == Some(parent_ref.as_str())
                    })
                    .count()
            })
            .sum();
        for parent in previous
            .iter()
            .filter(|f| f.pr.repo == repo.to_string() && f.pr.state == PrState::Open)
        {
            let (Some(parent_number), Some(parent_ref)) =
                (parent.pr.number, parent.pr.head_ref.as_deref())
            else {
                continue;
            };
            let Some(merged) = pulls.iter().find(|p| p.number == parent_number) else {
                continue;
            };
            let (merge_chain, base) = Self::surviving_merge_chain(pulls, merged);
            let base = base.as_str();
            if base.is_empty() {
                continue;
            }
            if merged.merged_at.is_none() || merged.head.ref_ != parent_ref {
                continue;
            }
            let mut children = previous
                .iter()
                .filter(|child| {
                    child.pr.repo == parent.pr.repo
                        && child.pr.state == PrState::Open
                        && child.pr.number.is_some()
                        && child.pr.base_ref.as_deref() == Some(parent_ref)
                })
                .collect::<Vec<_>>();
            children.sort_by_key(|child| {
                child
                    .pr
                    .number
                    .and_then(|number| st.serviced.get(&format!("pull {repo}#{number}")).copied())
                    .unwrap_or(OffsetDateTime::UNIX_EPOCH)
            });
            let guidance = self
                .merge_restack_guidance(run, repo, &merge_chain, base, child_reads_remaining)
                .await;
            for child in children {
                let Some(child_number) = child.pr.number else {
                    continue;
                };
                child_reads_remaining = child_reads_remaining.saturating_sub(1);
                let notice_subject = format!(
                    "Stacked PR #{child_number} retargeted after parent PR #{parent_number} merged"
                );
                let existing_notice = self
                    .store
                    .task_thread(child.task.id)
                    .await?
                    .into_iter()
                    .find(|message| message.subject.as_deref() == Some(notice_subject.as_str()));
                if let Some(notice) = existing_notice {
                    let automatic_prefix =
                        format!("Parent PR merged; PR #{child_number} now targets `");
                    let target = notice
                        .body
                        .strip_prefix(&automatic_prefix)
                        .and_then(|suffix| suffix.split_once('`').map(|(target, _)| target))
                        .filter(|target| !target.is_empty());
                    if let Some(target) = target {
                        if child.pr.base_ref.as_deref() != Some(target) {
                            let snapshot = PrSnapshot {
                                repo: child.pr.repo.clone(),
                                number: child_number,
                                state: child.pr.state,
                                title: child.pr.title.clone().unwrap_or_default(),
                                head_ref: child.pr.head_ref.clone().unwrap_or_default(),
                                head_sha: child.pr.head_sha.clone().unwrap_or_default(),
                                base_ref: target.to_owned(),
                                default_branch: None,
                                merged_at: child.pr.merged_at,
                                merge_commit_sha: child.pr.merge_commit_sha.clone(),
                                mergeable: child.pr.mergeable.clone(),
                            };
                            self.store
                                .update_pr_snapshot(&snapshot, self.clock.now())
                                .await?;
                        }
                        if let Some(mut pull) = pulls
                            .iter()
                            .find(|pull| pull.number == child_number)
                            .cloned()
                        {
                            pull.base.ref_ = target.to_owned();
                            refreshed_children.insert(child_number, pull);
                        }
                    } else {
                        self.store.clear_pr_stack_parent(&child.pr.url).await?;
                        detached_children.insert(child_number);
                    }
                    continue;
                }
                if run.left() > 0 {
                    st.serviced
                        .insert(format!("pull {repo}#{child_number}"), self.clock.now());
                }
                let child_path = format!("/pulls/{child_number}");
                st.fresh_next.insert(fresh_key(repo, &child_path));
                let child_fetch = self
                    .send::<PullRequest>(st, run, repo, projects, &child_path, true)
                    .await;
                let mut child_pull = match child_fetch {
                    Some(Some(Fetched::Fresh { body, .. })) => body,
                    // A confirmed 404 means the child is gone, so no retarget remains to do.
                    Some(None) => continue,
                    // Keep the list pass incomplete on errors, cap deferrals, or an unexpected
                    // 304. The list ETag must not hide this child from the next cycle.
                    Some(Some(Fetched::NotModified)) | None => {
                        st.fresh_next.insert(fresh_key(repo, &child_path));
                        complete = false;
                        continue;
                    }
                };
                if child_pull.state != "open" || child_pull.merged_at.is_some() {
                    continue;
                }
                if child_pull.base.ref_ != parent_ref {
                    if child_pull.base.ref_ == base {
                        self.delivery
                            .notify_retarget(
                                &child.task,
                                child_number,
                                parent_number,
                                base,
                                false,
                                &guidance,
                            )
                            .await?;
                        let snapshot =
                            crate::service::delivery::github::snapshot(repo, &child_pull, false);
                        self.store
                            .update_pr_snapshot(&snapshot, self.clock.now())
                            .await?;
                        self.store
                            .clear_pr_stack_parent(&child_pull.html_url)
                            .await?;
                        refreshed_children.insert(child_number, child_pull.clone());
                        continue;
                    }
                    let points_at_merged_intermediate = merge_chain
                        .iter()
                        .skip(1)
                        .any(|ancestor| ancestor.head.ref_ == child_pull.base.ref_);
                    if !points_at_merged_intermediate {
                        continue;
                    }
                }
                let effective =
                    crate::service::settings::effective(&*self.store, Some(child.task.project_id))
                        .await?;
                let writable = effective.retarget_stacked() && self.client.can_merge(repo).await;
                let patched = if writable && run.left() > 0 {
                    run.report.requests += 1;
                    match self.client.retarget(repo, child_number, base).await {
                        Ok(()) => true,
                        Err(e) => {
                            (self.log)(format!("cannot retarget PR #{child_number}: {e}"));
                            false
                        }
                    }
                } else {
                    if writable {
                        run.report.deferred += 1;
                    }
                    false
                };
                if patched {
                    child_pull.base.ref_ = base.to_string();
                }
                self.delivery
                    .notify_retarget(
                        &child.task,
                        child_number,
                        parent_number,
                        base,
                        !patched,
                        &guidance,
                    )
                    .await?;
                if patched {
                    let snapshot =
                        crate::service::delivery::github::snapshot(repo, &child_pull, false);
                    self.store
                        .update_pr_snapshot(&snapshot, self.clock.now())
                        .await?;
                    self.store
                        .clear_pr_stack_parent(&child_pull.html_url)
                        .await?;
                    refreshed_children.insert(child_number, child_pull.clone());
                } else {
                    self.store
                        .clear_pr_stack_parent(&child_pull.html_url)
                        .await?;
                    detached_children.insert(child_number);
                }
            }
        }
        Ok((complete, refreshed_children, detached_children))
    }

    /// Follow merged PR bases through the same list snapshot so a child of multiple merged
    /// ancestors lands on the first branch that still exists. Keep the immediate merged
    /// parent for the rebase cutoff; later ancestors determine only the destination and whether
    /// the whole chain was merged with true merge commits.
    fn surviving_merge_chain(
        pulls: &[PullRequest],
        merged: &PullRequest,
    ) -> (Vec<PullRequest>, String) {
        let mut chain = vec![merged.clone()];
        let mut base = merged.base.ref_.clone();
        let mut visited = HashSet::from([merged.head.ref_.clone()]);
        while let Some(ancestor) = pulls.iter().find(|pull| {
            pull.merged_at.is_some()
                && pull.head.ref_ == base
                && visited.insert(pull.head.ref_.clone())
        }) {
            chain.push(ancestor.clone());
            base.clone_from(&ancestor.base.ref_);
        }
        (chain, base)
    }

    async fn merge_restack_guidance(
        &self,
        run: &mut Run,
        repo: &RepoRef,
        merge_chain: &[PullRequest],
        default: &str,
        reserved_child_reads: usize,
    ) -> String {
        let Some(immediate) = merge_chain.first() else {
            return format!("Restack onto `origin/{default}` with `gh stack rebase`.");
        };
        let mut all_merge_commits = !merge_chain.is_empty();
        let mut confirmed_non_merge = false;
        let mut chain_verified = !merge_chain.is_empty();
        for merged in merge_chain {
            let Some(sha) = merged.merge_commit_sha.as_deref() else {
                all_merge_commits = false;
                chain_verified = false;
                continue;
            };
            if run.left() <= reserved_child_reads as u32 {
                all_merge_commits = false;
                chain_verified = false;
                break;
            }
            run.report.requests += 1;
            match self.client.merge_parent_count(repo, sha).await {
                Ok(parents) if parents > 1 => {}
                Ok(1) => {
                    all_merge_commits = false;
                    confirmed_non_merge = true;
                }
                Ok(_) | Err(_) => {
                    all_merge_commits = false;
                    chain_verified = false;
                }
            }
        }
        if chain_verified && all_merge_commits {
            return "The parent chain was merged with merge commits; no rebase is needed.".into();
        }
        let strategy = if chain_verified && confirmed_non_merge {
            "At least one parent in the merged chain was squash- or rebase-merged. "
        } else {
            "Restack "
        };
        format!(
            "{strategy}onto `origin/{default}` with `gh stack rebase`, or `git rebase --onto origin/{default} {}.",
            immediate.head.sha
        )
    }

    /// One GET, with its failure handled: the one gate every request passes. `None` after a
    /// failure, or with the cycle's cap spent (the work is then counted as deferred and done
    /// next cycle; a pending unconditional read stays pending).
    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repo: &RepoRef,
        projects: &[ProjectId],
        path: &str,
    ) -> Option<Fetched<T>> {
        self.send(st, run, repo, projects, path, false)
            .await
            .flatten()
    }

    /// `request`, where `missing_ok` reads a `404` as "this one thing is gone" (`Some(None)`)
    /// rather than as lost access to the repo.
    async fn send<T: serde::de::DeserializeOwned>(
        &self,
        st: &mut PollState,
        run: &mut Run,
        repo: &RepoRef,
        projects: &[ProjectId],
        path: &str,
        missing_ok: bool,
    ) -> Option<Option<Fetched<T>>> {
        if run.left() == 0 {
            run.report.deferred += 1;
            return None;
        }
        run.report.requests += 1;
        let pending = st.fresh_next.remove(&fresh_key(repo, path));
        let got = if pending || run.fresh_repos.contains(&repo.to_string()) {
            self.client.get_fresh::<T>(repo, path).await
        } else {
            self.client.get::<T>(repo, path).await
        };
        match got {
            Ok(got) => {
                if matches!(got, Fetched::NotModified) {
                    run.report.not_modified += 1;
                }
                run.ok_repos.insert(repo.to_string());
                Some(Some(got))
            }
            Err(GhError::NotFound) if missing_ok => Some(None),
            Err(e) => {
                match self.on_error(st, repo, projects, e).await {
                    Flow::Stop => run.stopped = true,
                    Flow::SkipRepo => {
                        run.skip.insert(repo.to_string());
                        run.ok_repos.remove(&repo.to_string());
                    }
                    Flow::Next => {}
                }
                None
            }
        }
    }

    async fn on_error(
        &self,
        st: &mut PollState,
        repo: &RepoRef,
        projects: &[ProjectId],
        e: GhError,
    ) -> Flow {
        let now = self.clock.now();
        (self.log)(e.to_string());
        match e {
            GhError::NoToken => {
                st.backoff.on_until(now + RETRY);
                self.health(TOKEN_SCOPE, HealthState::Missing, None).await;
                Flow::Stop
            }
            GhError::Unauthorized => {
                st.backoff.on_until(now + RETRY);
                self.health(TOKEN_SCOPE, HealthState::Rejected, Some(now + RETRY))
                    .await;
                Flow::Stop
            }
            GhError::RateLimited { until } => {
                st.backoff.on_until(until);
                self.health(TOKEN_SCOPE, HealthState::RateLimited, Some(until))
                    .await;
                Flow::Stop
            }
            GhError::Secondary => {
                let until = st.backoff.on_transient(now);
                self.health(TOKEN_SCOPE, HealthState::RateLimited, Some(until))
                    .await;
                Flow::Stop
            }
            GhError::Server(_) | GhError::Unreachable | GhError::Credentials => {
                let until = st.backoff.on_transient(now);
                self.health(TOKEN_SCOPE, HealthState::Unreachable, Some(until))
                    .await;
                Flow::Stop
            }
            GhError::NotFound => {
                st.repo_skip.insert(repo.to_string(), now + RETRY);
                for p in projects {
                    self.health(&p.to_string(), HealthState::NoAccess, Some(now + RETRY))
                        .await;
                }
                Flow::SkipRepo
            }
            GhError::Unexpected(_) | GhError::Decode | GhError::Graphql | GhError::Store(_) => {
                Flow::Next
            }
        }
    }

    async fn health(&self, scope: &str, state: HealthState, until: Option<OffsetDateTime>) {
        if let Err(e) = self.delivery.set_health(scope, state, until).await {
            (self.log)(format!("cannot record source health: {e}"));
        }
    }

    /// Whether applying a result worked (a failure is logged; its ETag is then not stored,
    /// so the next cycle reads it again).
    fn applied<T>(&self, r: Result<T, crate::service::delivery::DeliveryError>) -> bool {
        match r {
            Ok(_) => true,
            Err(e) => {
                (self.log)(format!("cannot apply a GitHub result: {e}"));
                false
            }
        }
    }

    async fn commit(&self, key: &str, etag: Option<String>) {
        if let Some(etag) = etag
            && let Err(e) = self.client.commit_etag(key, &etag).await
        {
            (self.log)(e.to_string());
        }
    }
}

/// The body of a fresh read, and its `(key, etag)` to commit.
fn split<T>(got: Option<Fetched<T>>) -> (Option<T>, Option<(String, String)>) {
    match got {
        Some(Fetched::Fresh {
            body, etag, key, ..
        }) => (Some(body), etag.map(|e| (key, e))),
        _ => (None, None),
    }
}

fn cache_fresh<T>(got: Option<Fetched<T>>) -> Option<CachedRead<T>> {
    match got {
        Some(Fetched::Fresh {
            body, etag, key, ..
        }) => Some(CachedRead { body, etag, key }),
        _ => None,
    }
}

/// Entries per page on every list read but the PR list (GitHub's most).
const PAGE: usize = 100;

/// A paged GitHub response: its entries, and how a further page joins it.
trait Pages: serde::de::DeserializeOwned + Send + Sized {
    fn entries(&self) -> usize;
    fn append(&mut self, more: Self);
    fn partial(&self) -> PartialPageBody;
    fn from_partial(partial: PartialPageBody) -> Option<Self>;
}

impl Pages for Vec<Review> {
    fn entries(&self) -> usize {
        self.len()
    }
    fn append(&mut self, more: Self) {
        self.extend(more);
    }
    fn partial(&self) -> PartialPageBody {
        PartialPageBody::Reviews(self.clone())
    }
    fn from_partial(partial: PartialPageBody) -> Option<Self> {
        match partial {
            PartialPageBody::Reviews(reviews) => Some(reviews),
            _ => None,
        }
    }
}

impl Pages for Vec<ReviewComment> {
    fn entries(&self) -> usize {
        self.len()
    }
    fn append(&mut self, more: Self) {
        self.extend(more);
    }
    fn partial(&self) -> PartialPageBody {
        PartialPageBody::ReviewComments(self.clone())
    }
    fn from_partial(partial: PartialPageBody) -> Option<Self> {
        match partial {
            PartialPageBody::ReviewComments(comments) => Some(comments),
            _ => None,
        }
    }
}

impl Pages for Vec<IssueComment> {
    fn entries(&self) -> usize {
        self.len()
    }
    fn append(&mut self, more: Self) {
        self.extend(more);
    }
    fn partial(&self) -> PartialPageBody {
        PartialPageBody::Conversation(self.clone())
    }
    fn from_partial(partial: PartialPageBody) -> Option<Self> {
        match partial {
            PartialPageBody::Conversation(comments) => Some(comments),
            _ => None,
        }
    }
}

impl Pages for CheckRuns {
    fn entries(&self) -> usize {
        self.check_runs.len()
    }
    fn append(&mut self, more: Self) {
        self.check_runs.extend(more.check_runs);
    }
    fn partial(&self) -> PartialPageBody {
        PartialPageBody::Checks(self.clone())
    }
    fn from_partial(partial: PartialPageBody) -> Option<Self> {
        match partial {
            PartialPageBody::Checks(checks) => Some(checks),
            _ => None,
        }
    }
}

/// The combined `state` covers every context; only the list of statuses is paged.
impl Pages for CombinedStatus {
    fn entries(&self) -> usize {
        self.statuses.len()
    }
    fn append(&mut self, more: Self) {
        self.statuses.extend(more.statuses);
    }
    fn partial(&self) -> PartialPageBody {
        PartialPageBody::Status(self.clone())
    }
    fn from_partial(partial: PartialPageBody) -> Option<Self> {
        match partial {
            PartialPageBody::Status(status) => Some(status),
            _ => None,
        }
    }
}

fn remember_partial_pages<T: Pages>(
    st: &mut PollState,
    cache_key: &str,
    body: &T,
    next_page: u32,
    etag: &Option<String>,
    key: &str,
) {
    st.partial_pages.insert(
        cache_key.to_string(),
        PartialPages {
            body: body.partial(),
            next_page,
            etag: etag.clone(),
            key: key.to_string(),
        },
    );
}

/// The reads `PollState::reads_applied` tracks.
const READ_REVIEWS: &str = "reviews";
const READ_COMMENTS: &str = "comments";
const READ_CONVERSATION: &str = "conversation";

fn applied_key(pr: &str, read: &str) -> String {
    format!("{pr} {read}")
}

fn reviews_path(n: i64) -> String {
    format!("/pulls/{n}/reviews?per_page={PAGE}")
}

fn comments_path(n: i64) -> String {
    format!("/pulls/{n}/comments?sort=created&direction=desc&per_page={PAGE}")
}

/// Open findings read again by id per PR and cycle.
const FINDING_CHECKS: usize = 5;

fn finding_path(id: i64) -> String {
    format!("/pulls/comments/{id}")
}

fn finding_key(repo: &RepoRef, id: i64) -> String {
    format!("finding {repo} {id}")
}

fn stack_descendants<'a>(
    rows: &'a [InFlight],
    parent: &InFlight,
    parent_ref: &str,
) -> Vec<&'a InFlight> {
    let mut descendants = Vec::new();
    let mut seen_refs = HashSet::from([parent_ref.to_string()]);
    let mut seen_urls = HashSet::new();
    let mut bases = vec![parent_ref.to_string()];
    while let Some(base) = bases.pop() {
        if !seen_refs.insert(base.clone()) && base != parent_ref {
            continue;
        }
        for child in rows.iter().filter(|row| {
            row.pr.url != parent.pr.url
                && row.pr.repo == parent.pr.repo
                && row.pr.state == PrState::Open
                && row.pr.base_ref.as_deref() == Some(base.as_str())
        }) {
            if !seen_urls.insert(child.pr.url.clone()) {
                continue;
            }
            descendants.push(child);
            if let Some(head_ref) = child.pr.head_ref.as_deref()
                && !seen_refs.contains(head_ref)
            {
                bases.push(head_ref.to_string());
            }
        }
    }
    descendants
}

fn stack_chain(
    rows: &[InFlight],
    parent: &InFlight,
    parent_ref: &str,
    leaf: &InFlight,
) -> Vec<i64> {
    let mut chain = parent.pr.number.into_iter().collect::<Vec<_>>();
    let Some(leaf_number) = leaf.pr.number else {
        return chain;
    };
    let mut path = Vec::new();
    let mut current = leaf;
    let mut seen = HashSet::new();
    loop {
        let Some(base_ref) = current.pr.base_ref.as_deref() else {
            return chain;
        };
        path.push(current);
        if base_ref == parent_ref {
            break;
        }
        if !seen.insert(base_ref.to_string()) {
            return chain;
        }
        let Some(next) = rows.iter().find(|row| {
            row.pr.url != current.pr.url
                && row.pr.repo == parent.pr.repo
                && row.pr.state == PrState::Open
                && row.pr.head_ref.as_deref() == Some(base_ref)
        }) else {
            return chain;
        };
        current = next;
    }
    path.reverse();
    chain.extend(path.iter().filter_map(|row| row.pr.number));
    if chain.last() != Some(&leaf_number) {
        chain.push(leaf_number);
    }
    chain
}

/// What the by-id reads of a PR's open findings returned.
#[derive(Default)]
struct FindingReads {
    fresh: Vec<ReviewComment>,
    /// Answered `404`: deleted on GitHub.
    gone: Vec<i64>,
}

fn files_path(n: i64) -> String {
    format!("/pulls/{n}/files?per_page={PAGE}")
}

fn conversation_path(n: i64) -> String {
    format!("/issues/{n}/comments?per_page={PAGE}")
}

fn checks_path(sha: &str) -> String {
    format!("/commits/{sha}/check-runs?per_page={PAGE}")
}

fn status_path(sha: &str) -> String {
    format!("/commits/{sha}/status?per_page={PAGE}")
}

/// A linked PR's identity for `PollState::ci_applied`.
fn pr_key(repo: &RepoRef, n: i64) -> String {
    format!("{repo}#{n}")
}

/// A read's identity for `PollState::fresh_next`.
fn fresh_key(repo: &RepoRef, path: &str) -> String {
    format!("{repo}{path}")
}

/// A piece of work's identity across cycles (for `PollState::serviced`). CI is the PR's,
/// whatever its head commit.
fn work_key(item: &WorkItem) -> String {
    let repo = &item.repo;
    match &item.kind {
        WorkKind::PullList => format!("list {repo}"),
        WorkKind::Pull(n) => format!("pull {repo}#{n}"),
        WorkKind::Ci(_) => match item.pr {
            Some(n) => format!("ci {repo}#{n}"),
            None => format!("ci {repo}"),
        },
        WorkKind::Reviews(n) => format!("reviews {repo}#{n}"),
        WorkKind::ReviewComments(n) => format!("comments {repo}#{n}"),
        WorkKind::Conversation(n) => format!("conversation {repo}#{n}"),
        WorkKind::Finding(id) => finding_key(repo, *id),
        WorkKind::Files(n) => format!("files {repo}#{n}"),
        WorkKind::Verdict(n) => format!("verdict {repo}#{n}"),
        WorkKind::Releases => format!("releases {repo}"),
        WorkKind::Tags => format!("tags {repo}"),
        WorkKind::Deployments => format!("deployments {repo}"),
    }
}

/// Whether `task`'s PR could move it under `delivery.auto_complete` (the setting aside): open
/// with a head, and the task claimed with green CI and no change request, or delivering
/// before Merged.
fn verdict_wanted(task: &crate::domain::Task, pr: &crate::domain::TaskPr) -> bool {
    if pr.state != PrState::Open || !pr.head_sha.as_deref().is_some_and(hex) {
        return false;
    }
    match task.status {
        TaskStatus::Claimed => {
            pr.ci_state == CiState::Passing && pr.review_state != ReviewState::ChangesRequested
        }
        TaskStatus::Delivering => task
            .delivery_stage
            .is_none_or(|s| s < DeliveryStage::Merged),
        _ => false,
    }
}

/// Whether `task`'s PR could need a review round Axle requests (`review_rounds`): open with
/// a head, the task claimed, CI passing (or none configured), no change request, and a
/// commit Codex reviewed already (round 1 is Codex's own; until it, nothing is read).
fn rounds_wanted(task: &crate::domain::Task, pr: &crate::domain::TaskPr) -> bool {
    !pr.review_marks.codex_commits.is_empty() && rounds_ready(task, pr)
}

/// `rounds_wanted` without the Codex round: whether a review state read anyway (for
/// `delivery.auto_complete`) is worth applying to the PR's review rounds.
fn rounds_ready(task: &crate::domain::Task, pr: &crate::domain::TaskPr) -> bool {
    pr.state == PrState::Open
        && pr.head_sha.as_deref().is_some_and(hex)
        && task.status == TaskStatus::Claimed
        && matches!(pr.ci_state, CiState::Passing | CiState::None)
        && pr.review_state != ReviewState::ChangesRequested
}

/// Whether `task`'s PR could auto-merge (`delivery.auto_merge`, the setting aside): open with
/// a head and green CI (or CI still running, with `pending`: GitHub's auto-merge may wait on
/// it), the task claimed, or delivering before Merged.
fn merge_wanted(task: &crate::domain::Task, pr: &crate::domain::TaskPr, pending: bool) -> bool {
    pr.state == PrState::Open
        && pr.head_sha.as_deref().is_some_and(hex)
        && (pr.ci_state == CiState::Passing || (pending && pr.ci_state == CiState::Pending))
        && match task.status {
            TaskStatus::Claimed => true,
            TaskStatus::Delivering => task
                .delivery_stage
                .is_none_or(|s| s < DeliveryStage::Merged),
            _ => false,
        }
}

/// Review-thread pages one verdict reads at most (100 threads each).
const MAX_THREAD_PAGES: u32 = 10;

/// A delivering task's PR as `PollState::verdicts_seen` remembers it.
fn verdict_key(pr: &crate::domain::TaskPr) -> String {
    format!(
        "{} {} {}",
        pr.head_sha.as_deref().unwrap_or_default(),
        pr.review_cursor,
        pr.review_comment_cursor
    )
}

/// A claimed task's PR as `PollState::rounds_seen` remembers it: `verdict_read_key`, its CI
/// word and its review-round marks.
fn rounds_key(pr: &crate::domain::TaskPr) -> String {
    let m = &pr.review_marks;
    format!(
        "{} {} {} {} {} {} {} {}",
        verdict_read_key(pr),
        pr.ci_state.as_str(),
        m.codex_commits.len(),
        m.requested_head.as_deref().unwrap_or_default(),
        m.wanted_head.as_deref().unwrap_or_default(),
        m.diff_head.as_deref().unwrap_or_default(),
        m.cap_reached,
        m.cap_noted
    )
}

/// How long a PR's review-state read counts for its stack's verdict without being read
/// again (see `PollState::verdict_reads`).
const VERDICT_READ_TTL: time::Duration = time::Duration::minutes(10);

/// A PR as `PollState::verdict_reads` remembers it: `verdict_key` and its mergeable state
/// (GitHub's `draft` among them, on a single PR read).
fn verdict_read_key(pr: &crate::domain::TaskPr) -> String {
    format!(
        "{} {}",
        verdict_key(pr),
        pr.mergeable.as_deref().unwrap_or_default()
    )
}

/// The earlier read `entry` of `pr` (key, verdict, when), if it still counts at `now`: read
/// at `pr`'s current head, review cursors and mergeable state, within `VERDICT_READ_TTL`.
fn carried_verdict(
    entry: Option<&(String, Verdict, OffsetDateTime)>,
    pr: &crate::domain::TaskPr,
    now: OffsetDateTime,
) -> Option<Verdict> {
    let (key, v, at) = entry?;
    (*key == verdict_read_key(pr) && now - *at <= VERDICT_READ_TTL).then(|| v.clone())
}

/// A linked PR's identity in `in_flight` (`None` for a PR Axle cannot read).
fn pr_id(f: &InFlight) -> Option<PrId> {
    f.pr.number.map(|n| (f.task.id, n))
}

/// How urgent `f`'s work is: an open PR whose head moved since its CI was applied first,
/// then one reviewed but not clean (changes requested, open findings, CI failing,
/// conflicting), then the rest.
fn priority(
    f: &InFlight,
    ci_applied: &HashMap<String, String>,
    open_findings: &HashMap<PrId, Vec<i64>>,
) -> u8 {
    let (Some(repo), Some(id)) = (RepoRef::parse(&f.pr.repo), pr_id(f)) else {
        return PRIORITY_REST;
    };
    let moved =
        f.pr.head_sha
            .as_deref()
            .is_none_or(|h| ci_applied.get(&pr_key(&repo, id.1)).map(String::as_str) != Some(h));
    if f.pr.state == PrState::Open && moved {
        PRIORITY_MOVED
    } else if f.pr.review_state == ReviewState::ChangesRequested
        || f.pr.ci_state == CiState::Failing
        || f.pr.mergeable.as_deref() == Some("dirty")
        || open_findings.contains_key(&id)
    {
        PRIORITY_UNCLEAN
    } else {
        PRIORITY_REST
    }
}

/// Phase 2's work for every open linked PR of `in_flight` (each PR of a task's stack on its
/// own): CI of the head commit, reviews, review comments, the conversation (review rounds)
/// and, for a head not applied yet, the changed files.
#[allow(clippy::too_many_arguments)]
fn review_work(
    in_flight: &[InFlight],
    repos: &BTreeMap<String, RepoWork>,
    skip: &HashSet<String>,
    first: &dyn Fn(&str, OffsetDateTime) -> OffsetDateTime,
    open_findings: &HashMap<PrId, Vec<i64>>,
    cursor: &HashMap<PrId, i64>,
    files_applied: &HashMap<String, String>,
    ci_applied: &HashMap<String, String>,
    verdicts_seen: &HashMap<PrId, String>,
    auto: &HashSet<ProjectId>,
    rounds_seen: &HashMap<PrId, (String, OffsetDateTime)>,
    (merge, merge_seen): (&MergeProjects, &HashMap<PrId, (String, OffsetDateTime)>),
    now: OffsetDateTime,
) -> Vec<WorkItem> {
    // Claimed tasks whose every open PR could complete them: only then is any of their
    // review states worth reading (an unread or unready PR keeps the stack pending).
    let mut unready: HashSet<TaskId> = HashSet::new();
    for f in in_flight.iter().filter(|f| f.pr.state == PrState::Open) {
        if f.task.status == TaskStatus::Claimed && !verdict_wanted(&f.task, &f.pr) {
            unready.insert(f.task.id);
        }
    }
    let mut items = Vec::new();
    for f in in_flight {
        let (Some(repo), Some(id)) = (RepoRef::parse(&f.pr.repo), pr_id(f)) else {
            continue;
        };
        let n = id.1;
        if f.pr.state != PrState::Open
            || !repos.contains_key(&f.pr.repo)
            || skip.contains(&f.pr.repo)
        {
            continue;
        }
        let rank = priority(f, ci_applied, open_findings);
        let item = |kind| WorkItem {
            repo: repo.clone(),
            task: Some(f.task.id),
            pr: Some(n),
            kind,
            waiting_since: first(&f.pr.repo, f.waiting_since),
            serviced: None,
            priority: rank,
        };
        // Before the PR's first read the head commit is unknown; the work is planned anyway
        // (phase 1 reads it) and done only with a commit to ask about.
        let sha =
            f.pr.head_sha
                .as_deref()
                .filter(|s| hex(s))
                .unwrap_or_default();
        items.push(item(WorkKind::Ci(sha.to_string())));
        items.push(item(WorkKind::Reviews(n)));
        items.push(item(WorkKind::ReviewComments(n)));
        items.push(item(WorkKind::Conversation(n)));
        // The changed files, while the head they were applied for is not the current one.
        let applied = files_applied.get(&pr_key(&repo, n)).map(String::as_str);
        if f.pr.head_sha.is_none() || f.pr.head_sha.as_deref() != applied {
            items.push(item(WorkKind::Files(n)));
        }
        // The stored open findings, read again by id: this PR's turn of the round-robin.
        let ids = open_findings.get(&id).map_or(&[][..], Vec::as_slice);
        for fid in finding_turn(ids, cursor.get(&id).copied()) {
            items.push(item(WorkKind::Finding(fid)));
        }
        // The review state for `delivery.auto_complete`: every cycle for a claimed task
        // whose open PRs all have green CI (resolving a thread leaves no trace in the REST
        // reads), and for a delivering one only after new review activity on this PR.
        let for_auto = auto.contains(&f.task.project_id)
            && verdict_wanted(&f.task, &f.pr)
            && match f.task.status {
                TaskStatus::Claimed => !unready.contains(&f.task.id),
                _ => verdicts_seen.get(&id) != Some(&verdict_key(&f.pr)),
            };
        // And for its review rounds (`review_rounds`): see `rounds_wanted`, once
        // anything moved since its last read, or that read is `VERDICT_READ_TTL` old.
        let for_rounds = rounds_wanted(&f.task, &f.pr)
            && rounds_seen
                .get(&id)
                .is_none_or(|(key, at)| *key != rounds_key(&f.pr) || now - *at > VERDICT_READ_TTL);
        // And for the auto-merge gate (`delivery.auto_merge`): see `merge_wanted`, once
        // anything moved since its last read, or that read is `VERDICT_READ_TTL` old.
        let for_merge = merge
            .get(&f.task.project_id)
            .is_some_and(|native| merge_wanted(&f.task, &f.pr, *native))
            && merge_seen
                .get(&id)
                .is_none_or(|(key, at)| *key != rounds_key(&f.pr) || now - *at > VERDICT_READ_TTL);
        if for_auto || for_rounds || for_merge {
            items.push(item(WorkKind::Verdict(n)));
        }
    }
    items
}

/// The open findings (`ids`) to read again this cycle: at most `FINDING_CHECKS`, in id order
/// starting after `cursor` (the last one read) and wrapping round, so every open finding
/// comes up in turn, oldest refreshed first, whatever the clock says.
fn finding_turn(ids: &[i64], cursor: Option<i64>) -> Vec<i64> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let start = cursor.map_or(0, |c| ids.partition_point(|id| *id <= c));
    let n = ids.len().min(FINDING_CHECKS);
    ids.iter().cycle().skip(start).take(n).copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_carried_verdict_counts_only_while_unchanged_and_recent() {
        use crate::domain::{PrLinkedBy, ProjectId, ReviewState};
        use time::macros::datetime;
        let t0 = datetime!(2026-11-28 10:00 UTC);
        let mut pr = crate::domain::TaskPr {
            task_id: TaskId::new(),
            project_id: ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(12),
            url: "https://github.com/acme/web/pull/12".into(),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some("feat/x".into()),
            base_ref: Some("main".into()),
            head_sha: Some("aa1".into()),
            title: None,
            state: PrState::Open,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: CiState::Passing,
            ci_failing: Vec::new(),
            checked_at: Some(t0),
            mergeable: Some("clean".into()),
            review_state: ReviewState::None,
            review_comment_cursor: 3,
            review_cursor: 2,
            review_rounds: 1,
            review_marks: Default::default(),
            linked_at: t0,
            position: 1,
            of: 2,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
        };
        let v = Verdict {
            head_sha: "aa1".into(),
            open: true,
            draft: false,
            conflicting: false,
            reviewed_on_head: true,
            changes_requested: false,
            threads_complete: true,
            threads: Vec::new(),
            codex_rounds: Vec::new(),
            request_pending: false,
            cap_marker: false,
            ..Verdict::default()
        };
        let entry = (verdict_read_key(&pr), v.clone(), t0);
        let minutes = |m: i64| t0 + time::Duration::minutes(m);
        assert_eq!(carried_verdict(Some(&entry), &pr, minutes(9)), Some(v));
        // Too old: a thread may have been reopened, or the PR turned draft, since.
        assert_eq!(carried_verdict(Some(&entry), &pr, minutes(11)), None);
        // GitHub's mergeable state moved (`draft` on a single PR read).
        pr.mergeable = Some("draft".into());
        assert_eq!(carried_verdict(Some(&entry), &pr, minutes(1)), None);
        pr.mergeable = Some("clean".into());
        // New review activity.
        pr.review_comment_cursor = 4;
        assert_eq!(carried_verdict(Some(&entry), &pr, minutes(1)), None);
        assert_eq!(carried_verdict(None, &pr, minutes(1)), None);
    }

    #[test]
    fn finding_turns_go_round_every_open_finding() {
        let ids: Vec<i64> = (1..=12).collect();
        assert_eq!(finding_turn(&ids, None), [1, 2, 3, 4, 5]);
        assert_eq!(finding_turn(&ids, Some(5)), [6, 7, 8, 9, 10]);
        assert_eq!(finding_turn(&ids, Some(10)), [11, 12, 1, 2, 3]);
        // A cursor whose finding has since settled goes on from the next one.
        assert_eq!(finding_turn(&[2, 4, 9], Some(5)), [9, 2, 4]);
        assert_eq!(finding_turn(&[3, 1, 3], Some(99)), [1, 3]);
        assert!(finding_turn(&[], Some(1)).is_empty());
    }
}
