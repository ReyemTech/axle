//! **Merge** from Needs you and the app (`docs/delivery.md`, "Merging a ready stack"): the
//! owner's request that Axle merge a stack's ready run, shared by the web UI
//! (`POST /ui/needs/merge`) and the operator API (`/v1/operator/tasks/{id}/merge`).
//!
//! A stack is a chain of open PRs of one project and repository, the bottom first, each based
//! on the head branch of the one below (one child per level), holding at least one delivering
//! task's PR. Its ready run is the PRs from the bottom up that are ready, read from the
//! engine's snapshots: the task delivering, open, not a draft, not queued or removed from the
//! queue at its head, CI passing, GitHub's merge state `clean` or `blocked`, no blocking
//! review thread and main not red. Pressing Merge writes an `owner_merge` engine mark on each
//! PR of that run (`delivery::engine::owner_merge`); auto-merge's rule merges them bottom
//! first. A run takes only the PRs that were ready when the owner pressed. Nothing new is
//! stored: progress is the run's PRs that are no longer open.

use crate::delivery::engine::execute::GAVE_UP_FOR_NOW;
use time::format_description::well_known::Rfc3339;

use super::{DeliveryError, DeliveryService};
use crate::delivery::engine::approval::{Judgement, Scope, approval_of, judge};
use crate::delivery::engine::decide::auto_merge::{
    RELEASE_BRANCH_PREFIX, blocking_threads, pause_marked,
};
use crate::delivery::engine::model::{CheckRollup, CrState, MergeState as GhMerge, PrSnapshot};
use crate::delivery::engine::owner_merge::{
    OWNER_MERGE_HEAD, OWNER_MERGE_RULE, OwnerMerge, judged, requested,
};
use crate::delivery::engine::risk_tiers::{Tier, classify};
use crate::delivery::github::client::GithubClient;
use crate::delivery::links::RepoRef;
use crate::domain::{PrState, ProjectId, Task, TaskEventKind, TaskId, TaskPr, TaskStatus};
use crate::store::{
    EngineMark, EngineMarkWrite, NewEngineWork, PrKey, REPO_WORK, TaskFilter, WorkOrigin,
    WorkReason,
};

/// The statuses whose tasks' open PRs can be part of a stack.
pub const IN_FLIGHT: [TaskStatus; 3] = [
    TaskStatus::Claimed,
    TaskStatus::Review,
    TaskStatus::Delivering,
];
/// High-risk paths named per PR.
const PATHS_SHOWN: usize = 5;

/// One open PR of a stack, as the card and the API show it.
#[derive(Debug, Clone)]
pub struct StackPr {
    pub task_id: TaskId,
    pub repo: String,
    pub number: i64,
    pub url: String,
    pub title: String,
    pub head: String,
    /// Why it is not ready, in words (`CI is failing`); `None`: ready.
    pub why: Option<String>,
    /// High risk by `delivery.auto_merge_tiers` without a standing owner approval.
    pub high: bool,
    /// The high-risk paths and the globs they matched (`` `Cargo.toml` matches `Cargo.toml` ``).
    pub high_paths: Vec<String>,
    /// A release PR (`release-plz-*`) auto-merge leaves alone.
    pub release: bool,
    pub paused: bool,
    /// The owner's standing merge request on it: `Ok` while it holds, `Err` once a push left
    /// its scope (why, in words).
    pub request: Option<Result<OwnerMerge, String>>,
    snapshot: Option<PrSnapshot>,
}

impl StackPr {
    pub fn ready(&self) -> bool {
        self.why.is_none()
    }

    /// Its state in words, for the card: `ready`, or why not.
    pub fn state_words(&self) -> &str {
        self.why.as_deref().unwrap_or("ready")
    }

    pub fn risk_word(&self) -> &'static str {
        if self.high { "high risk" } else { "low risk" }
    }

    fn key(&self, host: &str) -> PrKey {
        PrKey {
            forge: "github".into(),
            host: host.into(),
            repo_path: self.repo.clone(),
            number: self.number,
        }
    }
}

/// Where a stack's merge stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeState {
    /// Its bottom PR (at least) is ready and nothing is merging.
    Ready,
    /// No PR from the bottom up is ready.
    NotReady,
    /// A run the owner asked for is under way.
    Merging,
    /// A run stopped: a push beyond its scope, a removal from the merge queue, a failed merge.
    Stopped,
    /// The run the owner asked for is merged, and none of its PRs is open.
    Merged,
    /// Merging from the app is off for the project, or no merge credential covers the repo.
    Unavailable,
}

impl MergeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotReady => "not_ready",
            Self::Merging => "merging",
            Self::Stopped => "stopped",
            Self::Merged => "merged",
            Self::Unavailable => "unavailable",
        }
    }
}

/// How far a run got: `merged` of its `total` PRs are no longer open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub merged: usize,
    pub total: usize,
}

/// A stack's merge state: what the Needs you card, the task page and
/// `GET /v1/operator/tasks/{id}/merge` show.
#[derive(Debug, Clone)]
pub struct MergeStatus {
    pub state: MergeState,
    pub project: ProjectId,
    /// The bottom PR's task: the card's subject.
    pub task: TaskId,
    /// The stack's open PRs, the bottom first.
    pub prs: Vec<StackPr>,
    /// How many PRs from the bottom up are ready: the run Merge takes.
    pub ready: usize,
    /// Why it cannot be merged now, or why the run stopped, in words.
    pub reasons: Vec<String>,
    pub progress: Option<Progress>,
    /// The run's request id while one is under way (or stopped).
    pub intent: Option<String>,
    /// Auto-merge takes the ready run itself (on, not paused, low risk or approved, and it
    /// has not given up for now on the bottom PR at its head).
    pub auto_takes: bool,
    /// Why auto-merge gave up for now on the bottom PR at its head (`GAVE_UP_FOR_NOW`): the
    /// card's preview leads with it, and Merge is the owner's way through meanwhile.
    pub gave_up: Option<String>,
    /// What the owner saw: Merge applies only while it is unchanged.
    pub fingerprint: String,
}

impl MergeStatus {
    /// The PRs Merge takes now.
    pub fn run(&self) -> &[StackPr] {
        &self.prs[..self.ready]
    }

    /// The numbers of the run under way (the request's), else of the ready run.
    pub fn run_numbers(&self) -> Vec<i64> {
        self.prs
            .first()
            .and_then(|p| p.request.as_ref()?.as_ref().ok())
            .map(|r| r.run.clone())
            .unwrap_or_else(|| self.run().iter().map(|p| p.number).collect())
    }

    /// A PR of the ready run is high risk: Merge also approves it, so the owner confirms.
    pub fn approval_required(&self) -> bool {
        self.run().iter().any(|p| p.high)
    }

    pub fn risk_word(&self) -> &'static str {
        if self.approval_required() {
            "high risk"
        } else {
            "low risk"
        }
    }

    /// The button's words: `Merge PR`, `Merge stack (3 PRs)` or `Merge 2 PRs`.
    pub fn button(&self) -> String {
        match (self.ready, self.prs.len()) {
            (1, 1) => "Merge PR".into(),
            (r, t) if r == t => format!("Merge stack ({t} PRs)"),
            (1, _) => "Merge 1 PR".into(),
            (r, _) => format!("Merge {r} PRs"),
        }
    }

    /// The confirm dialog's opener: the button's words and an ellipsis.
    pub fn opener(&self) -> String {
        format!("{}…", self.button())
    }

    /// `2 of 4 ready`.
    pub fn ready_words(&self) -> String {
        format!("{} of {} ready", self.ready, self.prs.len())
    }

    /// What holds the PR above the ready run, when one does: `PR #14: CI is failing`.
    pub fn holding(&self) -> Option<String> {
        let p = self.prs.get(self.ready)?;
        Some(format!("PR #{}: {}", p.number, p.why.as_deref()?))
    }

    /// The high-risk paths of the ready run, each with its PR.
    pub fn high_paths(&self) -> Vec<String> {
        self.run()
            .iter()
            .flat_map(|p| {
                p.high_paths
                    .iter()
                    .map(move |g| format!("#{}: {g}", p.number))
            })
            .collect()
    }

    /// The confirm dialog's words for a high-risk run.
    pub fn confirm_words(&self) -> String {
        format!(
            "Merging also approves the high-risk changes ({}). A later push beyond these \
             changes stops the run and asks you again.",
            self.high_paths().join("; ")
        )
    }

    /// Whether Needs you shows it: something is ready that auto-merge won't take, and no run
    /// is under way.
    pub fn card(&self) -> bool {
        self.ready > 0
            && !self.auto_takes
            && matches!(
                self.state,
                MergeState::Ready | MergeState::Stopped | MergeState::Unavailable
            )
    }

    /// `merging 2 of 3`, while a run is under way.
    pub fn progress_words(&self) -> Option<String> {
        let p = self.progress?;
        (self.state == MergeState::Merging)
            .then(|| format!("merging {} of {}", (p.merged + 1).min(p.total), p.total))
    }
}

/// Why Merge was refused (nothing was written).
#[derive(Debug, thiserror::Error)]
pub enum OwnerMergeError {
    #[error("{0}")]
    Unavailable(String),
    #[error("a merge you asked for is under way")]
    InProgress,
    #[error("the stack changed since it was shown; look at it again")]
    CardChanged,
    #[error("not ready to merge: {}", .0.join("; "))]
    NotReady(Vec<String>),
    #[error("a PR of the run is high risk: confirm that you approve it")]
    ApprovalRequired,
    #[error("this task has no open pull request in a stack")]
    NoStack,
    #[error(transparent)]
    Delivery(#[from] DeliveryError),
}

impl From<crate::store::StoreError> for OwnerMergeError {
    fn from(e: crate::store::StoreError) -> Self {
        Self::Delivery(e.into())
    }
}

/// Why PR `s` (of task `task`; `bottom`: the stack's lowest open PR) is not ready, in words.
fn why_not(
    task: &Task,
    s: Option<&PrSnapshot>,
    marks: &[EngineMark],
    cutoff: crate::domain::Severity,
    bottom: bool,
) -> Option<String> {
    if task.status != TaskStatus::Delivering {
        return Some(format!(
            "its task is {}, not delivering",
            task.status.as_str()
        ));
    }
    let Some(s) = s else {
        return Some("Axle has not read it yet".into());
    };
    if s.change.state != CrState::Open {
        return Some(format!("it is {}", s.change.state.as_str()));
    }
    if s.change.draft {
        return Some("it is a draft".into());
    }
    if s.queued().is_some() {
        return Some("it is in the merge queue".into());
    }
    let head = s.change.head_sha.as_str();
    if s.dequeued().is_some_and(|r| {
        r.head_sha
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(head))
    }) {
        return Some("it was removed from the merge queue at this head".into());
    }
    let default = s
        .change
        .default_branch
        .as_deref()
        .or(s.main.as_ref().map(|m| m.branch.as_str()));
    if bottom && default.is_some_and(|d| d != s.change.target_branch) {
        return Some(format!(
            "it is stacked on `{}`; GitHub has not retargeted it yet",
            s.change.target_branch
        ));
    }
    match s.checks.rollup {
        CheckRollup::Passing => {}
        CheckRollup::Failing => return Some("CI is failing".into()),
        CheckRollup::Pending => return Some("CI is still running".into()),
        CheckRollup::None => return Some("it has no CI checks to pass".into()),
    }
    match s.change.merge_state {
        GhMerge::Clean | GhMerge::Blocked => {}
        GhMerge::Unknown => return Some("GitHub is still computing whether it can merge".into()),
        other => return Some(format!("it is {} on GitHub", other.as_str())),
    }
    let live = crate::delivery::engine::decide::review_round::live_marks(s, marks);
    let threads = blocking_threads(s, &live, cutoff).len();
    if threads > 0 {
        return Some(format!(
            "{threads} unresolved review thread{} at or above {}",
            if threads == 1 { "" } else { "s" },
            cutoff.as_str()
        ));
    }
    if s.main.as_ref().is_some_and(|m| m.is_red()) {
        return Some("main is red".into());
    }
    None
}

/// The open chains of one repository's open PRs, given as `(head branch, base branch)`:
/// from each PR whose base is no other PR's head branch, up through the single PR based on
/// its head branch, level by level (a level with two children ends it). Indexes into `prs`.
fn chains(prs: &[(&str, &str)]) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    for (b, (_, base)) in prs.iter().enumerate() {
        if prs.iter().any(|(head, _)| !head.is_empty() && head == base) {
            continue;
        }
        let mut chain = vec![b];
        let mut at = b;
        loop {
            let head = prs[at].0;
            let mut up = (0..prs.len()).filter(|i| !head.is_empty() && prs[*i].1 == head);
            match (up.next(), up.next()) {
                (Some(c), None) if !chain.contains(&c) => {
                    chain.push(c);
                    at = c;
                }
                _ => break,
            }
        }
        out.push(chain);
    }
    out
}

impl DeliveryService {
    /// Every stack of the projects in `only` (all projects: `None`) holding a delivering
    /// task's open PR, with its merge state. `merger`: the merge credential's client.
    pub async fn merge_stacks(
        &self,
        merger: Option<&GithubClient>,
        only: Option<ProjectId>,
    ) -> Result<Vec<MergeStatus>, DeliveryError> {
        let mut tasks: Vec<Task> = Vec::new();
        for status in IN_FLIGHT {
            tasks.extend(
                self.store
                    .list_tasks(&TaskFilter {
                        project: only,
                        status: Some(status),
                        ..TaskFilter::default()
                    })
                    .await?,
            );
        }
        if !tasks.iter().any(|t| t.status == TaskStatus::Delivering) {
            return Ok(Vec::new());
        }
        let ids: Vec<TaskId> = tasks.iter().map(|t| t.id).collect();
        let prs = self.store.task_prs(&ids).await?;
        self.stacks_of(merger, &tasks, prs).await
    }

    /// `merge_stacks` over `tasks` (the in-flight tasks: claimed, in review, delivering) and
    /// their PR rows `prs`, read already (Needs you reads them for its other cards).
    pub async fn stacks_of(
        &self,
        merger: Option<&GithubClient>,
        tasks: &[Task],
        prs: Vec<TaskPr>,
    ) -> Result<Vec<MergeStatus>, DeliveryError> {
        // Only projects with a delivering task: nothing else can be ready.
        let delivering: std::collections::HashSet<ProjectId> = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Delivering)
            .map(|t| t.project_id)
            .collect();
        let tasks: Vec<&Task> = tasks
            .iter()
            .filter(|t| IN_FLIGHT.contains(&t.status) && delivering.contains(&t.project_id))
            .collect();
        let prs: Vec<TaskPr> = prs
            .into_iter()
            .filter(|p| {
                p.state == PrState::Open
                    && p.number.is_some()
                    && p.head_sha.as_deref().is_some_and(|h| !h.is_empty())
                    && tasks.iter().any(|t| t.id == p.task_id)
            })
            .collect();
        let mut groups: std::collections::BTreeMap<(ProjectId, String), Vec<TaskPr>> =
            std::collections::BTreeMap::new();
        for p in prs {
            groups
                .entry((p.project_id, p.repo.to_ascii_lowercase()))
                .or_default()
                .push(p);
        }
        let by_id: std::collections::HashMap<TaskId, &Task> =
            tasks.iter().map(|t| (t.id, *t)).collect();
        let mut picked: Vec<(ProjectId, Vec<&TaskPr>)> = Vec::new();
        for ((project, _), group) in &groups {
            let edges: Vec<(&str, &str)> = group
                .iter()
                .map(|p| {
                    (
                        p.head_ref.as_deref().unwrap_or_default(),
                        p.base_ref.as_deref().unwrap_or_default(),
                    )
                })
                .collect();
            for chain in chains(&edges) {
                let chain: Vec<&TaskPr> = chain.into_iter().map(|i| &group[i]).collect();
                if !chain.iter().any(|p| {
                    by_id
                        .get(&p.task_id)
                        .is_some_and(|t| t.status == TaskStatus::Delivering)
                }) {
                    continue;
                }
                picked.push((*project, chain));
            }
        }
        if picked.is_empty() {
            return Ok(Vec::new());
        }
        // One read of each kind for every chain: a board's stacks cost no more store calls
        // than one stack's (the shared Needs you computation runs on every pulse).
        let keys: Vec<PrKey> = picked
            .iter()
            .flat_map(|(_, chain)| chain.iter().map(|p| self.key_of(p)))
            .collect();
        let marks = self.store.engine_marks_of(&keys).await?;
        let snapshots: std::collections::HashMap<PrKey, crate::store::StoredSnapshot> = self
            .store
            .pr_snapshots(&keys)
            .await?
            .into_iter()
            .map(|s| (s.key.clone(), s))
            .collect();
        let actions = self
            .store
            .latest_engine_actions_of_rule("auto_merge", &keys)
            .await?;
        let all = crate::service::settings::all_effective(&*self.store).await?;
        let mut out = Vec::with_capacity(picked.len());
        for (project, chain) in &picked {
            let read = Reads {
                marks: &marks,
                snapshots: &snapshots,
                actions: &actions,
            };
            out.push(
                self.stack_status(
                    merger,
                    *project,
                    chain,
                    &by_id,
                    all.get(Some(*project)),
                    read,
                )
                .await,
            );
        }
        Ok(out)
    }

    fn key_of(&self, p: &TaskPr) -> PrKey {
        PrKey {
            forge: "github".into(),
            host: self.engine_host.clone(),
            repo_path: p.repo.clone(),
            number: p.number.unwrap_or_default(),
        }
    }

    async fn stack_status(
        &self,
        merger: Option<&GithubClient>,
        project: ProjectId,
        chain: &[&TaskPr],
        tasks: &std::collections::HashMap<TaskId, &Task>,
        settings: &crate::settings::Effective,
        read: Reads<'_>,
    ) -> MergeStatus {
        let keys: Vec<PrKey> = chain.iter().map(|p| self.key_of(p)).collect();
        // Only this chain's marks: `requested_of` matches on the number alone.
        let marks: Vec<EngineMark> = read
            .marks
            .iter()
            .filter(|m| keys.contains(&m.key))
            .cloned()
            .collect();
        let tiers = settings.auto_merge_tiers();
        let growth = settings.approval_max_growth();
        let cutoff = settings.blocking_severity();
        let mut prs = Vec::with_capacity(chain.len());
        for (i, (p, k)) in chain.iter().zip(&keys).enumerate() {
            let own: Vec<EngineMark> = marks
                .iter()
                .filter(|m| m.key.number == k.number && m.key.repo_path == k.repo_path)
                .cloned()
                .collect();
            let snapshot = read
                .snapshots
                .get(k)
                .and_then(|s| PrSnapshot::from_stored(s).ok());
            let task = tasks.get(&p.task_id).copied();
            let why = match task {
                Some(t) => why_not(t, snapshot.as_ref(), &own, cutoff, i == 0),
                None => Some("its task is not in flight".into()),
            };
            let (high, high_paths, release, request) = match &snapshot {
                Some(s) => {
                    let verdict = classify(&tiers, &s.change.files, s.change.files_complete);
                    let approved = approval_of(&own).is_some_and(|scope| {
                        matches!(
                            judge(&scope, &s.change.files, s.change.files_complete, growth),
                            Judgement::Kept { .. }
                        )
                    });
                    let high = verdict.tier == Tier::High && !approved;
                    let mut paths: Vec<String> = verdict
                        .matched
                        .iter()
                        .filter(|m| m.tier == Tier::High)
                        .take(PATHS_SHOWN)
                        .map(|m| match &m.glob {
                            Some(g) => format!("`{}` matches `{g}`", m.path),
                            None => format!("`{}` matches no glob", m.path),
                        })
                        .collect();
                    if paths.is_empty()
                        && high
                        && let Some(r) = verdict.reason
                    {
                        paths.push(r);
                    }
                    (
                        high,
                        if high { paths } else { Vec::new() },
                        s.change.source_branch.starts_with(RELEASE_BRANCH_PREFIX),
                        judged(&own, &s.change.files, s.change.files_complete, growth),
                    )
                }
                None => (false, Vec::new(), false, None),
            };
            prs.push(StackPr {
                task_id: p.task_id,
                repo: p.repo.clone(),
                number: k.number,
                url: p.url.clone(),
                title: p.title.clone().unwrap_or_default(),
                head: p.head_sha.clone().unwrap_or_default(),
                why,
                high,
                high_paths,
                release,
                paused: pause_marked(&own),
                request,
                snapshot,
            });
        }
        let ready = prs.iter().take_while(|p| p.ready()).count();
        let mut reasons = Vec::new();
        let mut progress = None;
        let mut intent = None;
        // A run under way: the bottom PR's request names it (the engine acts on no other; a
        // request on a PR above an unasked bottom is a press whose writes did not finish).
        let mut state = match prs.first().filter(|p| p.request.is_some()) {
            Some(p) => {
                if let Some(r) = requested_of(&marks, p.number) {
                    let open = r
                        .run
                        .iter()
                        .filter(|n| prs.iter().any(|x| x.number == **n))
                        .count();
                    progress = Some(Progress {
                        merged: r.run.len().saturating_sub(open),
                        total: r.run.len(),
                    });
                    intent = Some(r.intent);
                }
                let stop = match &p.request {
                    Some(Err(why)) => Some(format!(
                        "PR #{} {}: {why}",
                        p.number,
                        crate::delivery::engine::owner_merge::CHANGED_WORDS
                    )),
                    _ => stopped(newest_auto_merge(read.actions, &keys, p)),
                };
                match stop {
                    Some(why) => {
                        reasons.push(why);
                        MergeState::Stopped
                    }
                    None => MergeState::Merging,
                }
            }
            None if ready > 0 => MergeState::Ready,
            None => MergeState::NotReady,
        };
        if state == MergeState::NotReady
            && let Some(p) = prs.first()
            && let Some(why) = &p.why
        {
            reasons.push(format!("PR #{}: {why}", p.number));
        }
        if matches!(state, MergeState::Ready | MergeState::Stopped)
            && let Some(why) = self.unavailable(merger, chain[0], settings).await
        {
            reasons.push(why);
            if state == MergeState::Ready {
                state = MergeState::Unavailable;
            }
        }
        let on = settings.auto_merge() == "on" && !settings.auto_merge_paused();
        let gave_up = match prs.first() {
            Some(p)
                if on
                    && matches!(state, MergeState::Ready | MergeState::Unavailable)
                    && ready > 0 =>
            {
                newest_auto_merge(read.actions, &keys, p)
                    .filter(|a| {
                        matches!(a.action_kind.as_deref(), Some("merge_pr" | "merge_stack"))
                    })
                    .and_then(|a| {
                        // A GitHub message may itself contain the cooldown marker.
                        // Only the executor's prefix signals an exhausted attempt.
                        let rest = a.reason.strip_prefix("attempt ")?;
                        let (attempt, reason) = rest.split_once(" failed")?;
                        attempt.parse::<i64>().ok()?;
                        let reason = reason
                            .strip_prefix(": ")
                            .or_else(|| reason.strip_prefix(" ("))?;
                        reason
                            .starts_with(GAVE_UP_FOR_NOW)
                            .then(|| format!("auto-merge of PR #{} {reason}", p.number))
                    })
            }
            _ => None,
        };
        if let Some(why) = &gave_up {
            reasons.insert(0, why.clone());
        }
        let auto_takes = on
            && gave_up.is_none()
            && prs[..ready].iter().all(|p| {
                !p.high
                    && !p.paused
                    && (!p.release || settings.auto_merge_release_prs())
                    && p.request.is_none()
            });
        let mut parts: Vec<String> = vec![state.as_str().into(), ready.to_string()];
        parts.extend(
            prs[..ready]
                .iter()
                .map(|p| format!("{}@{}:{}", p.number, p.head, p.risk_word())),
        );
        parts.extend(reasons.iter().cloned());
        let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        MergeStatus {
            state,
            project,
            task: prs[0].task_id,
            fingerprint: crate::ui::needs::fingerprint(&refs),
            prs,
            ready,
            reasons,
            progress,
            intent,
            auto_takes,
            gave_up,
        }
    }

    /// Why Merge cannot be offered for a stack whose bottom is `bottom`: the project's
    /// switch, or no merge credential for its repository.
    async fn unavailable(
        &self,
        merger: Option<&GithubClient>,
        bottom: &TaskPr,
        settings: &crate::settings::Effective,
    ) -> Option<String> {
        if !settings.allow_ui_merge() {
            return Some(
                "Merging from Axle is off for this project (delivery.allow_ui_merge)".into(),
            );
        }
        let repo = RepoRef::parse(&bottom.repo)?;
        match merger {
            Some(m) if m.can_merge(&repo).await => None,
            _ => Some(format!(
                "No merge credential covers {}: install the GitHub App, store a merge token, \
                 or set AXL_GITHUB_MERGE_TOKEN",
                bottom.repo
            )),
        }
    }

    /// The merge state of the stack holding task `id`'s open PR; else of the run its last
    /// merge request started (merged once none of its PRs is open).
    pub async fn merge_status(
        &self,
        merger: Option<&GithubClient>,
        id: TaskId,
    ) -> Result<Option<MergeStatus>, DeliveryError> {
        let Some(task) = self.store.get_task(id).await? else {
            return Ok(None);
        };
        let stacks = self.merge_stacks(merger, Some(task.project_id)).await?;
        let own = self.store.task_prs(&[id]).await?;
        let mine = |s: &MergeStatus| {
            s.prs.iter().any(|p| {
                own.iter()
                    .any(|o| o.number == Some(p.number) && o.repo == p.repo)
            })
        };
        if let Some(s) = stacks.iter().find(|s| mine(s)) {
            return Ok(Some(s.clone()));
        }
        // Its PRs merged: the run its newest request named.
        let keys: Vec<PrKey> = own
            .iter()
            .filter_map(|p| {
                Some(PrKey {
                    forge: "github".into(),
                    host: self.engine_host.clone(),
                    repo_path: p.repo.clone(),
                    number: p.number?,
                })
            })
            .collect();
        if keys.is_empty() {
            return Ok(None);
        }
        let marks = self
            .store
            .engine_marks_of_rule(OWNER_MERGE_RULE, &keys)
            .await?;
        let Some((repo, run)) = keys.iter().find_map(|k| {
            let own: Vec<EngineMark> = marks
                .iter()
                .filter(|m| m.key.number == k.number && m.key.repo_path == k.repo_path)
                .cloned()
                .collect();
            requested(&own).map(|r| (k.repo_path.clone(), r))
        }) else {
            return Ok(None);
        };
        if let Some(s) = stacks.iter().find(|s| {
            s.prs
                .iter()
                .any(|p| p.repo == repo && run.run.contains(&p.number))
        }) {
            return Ok(Some(s.clone()));
        }
        Ok(Some(MergeStatus {
            state: MergeState::Merged,
            project: task.project_id,
            task: id,
            prs: Vec::new(),
            ready: 0,
            reasons: Vec::new(),
            progress: Some(Progress {
                merged: run.run.len(),
                total: run.run.len(),
            }),
            intent: Some(run.intent.clone()),
            auto_takes: false,
            gave_up: None,
            fingerprint: crate::ui::needs::fingerprint(&["merged", &run.intent]),
        }))
    }

    /// **Merge**: asks Axle to merge the ready run of the stack holding task `id`'s open PR,
    /// while it is still the stack the owner saw (`fingerprint`). A high-risk PR in the run
    /// needs `approve_high_risk`: the press approves it. `intent` is the request's id, `via`
    /// the operator token pressed through. Writes one `owner_merge` mark per PR of the run and
    /// a note in the bottom task's thread.
    pub async fn start_owner_merge(
        &self,
        merger: Option<&GithubClient>,
        id: TaskId,
        fingerprint: &str,
        approve_high_risk: bool,
        intent: &str,
        via: Option<crate::domain::TokenId>,
    ) -> Result<MergeStatus, OwnerMergeError> {
        let status = self
            .merge_status(merger, id)
            .await?
            .filter(|s| !s.prs.is_empty())
            .ok_or(OwnerMergeError::NoStack)?;
        match status.state {
            MergeState::Unavailable => {
                return Err(OwnerMergeError::Unavailable(status.reasons.join("; ")));
            }
            MergeState::Merging => return Err(OwnerMergeError::InProgress),
            _ => {}
        }
        if status.fingerprint != fingerprint {
            return Err(OwnerMergeError::CardChanged);
        }
        if status.ready == 0 {
            return Err(OwnerMergeError::NotReady(status.reasons.clone()));
        }
        if status.state == MergeState::Stopped
            && let Some(why) = self.unavailable_for(merger, &status).await?
        {
            return Err(OwnerMergeError::Unavailable(why));
        }
        if status.approval_required() && !approve_high_risk {
            return Err(OwnerMergeError::ApprovalRequired);
        }
        let Some(repo) = status.prs.first().and_then(|p| RepoRef::parse(&p.repo)) else {
            return Err(OwnerMergeError::Unavailable(
                "the pull request repository is invalid".into(),
            ));
        };
        let target = crate::delivery::engine::model::ForgeRepo {
            forge: crate::delivery::engine::model::ForgeKind::Github,
            host: self.engine_host.clone(),
            path: repo.to_string(),
        };
        if !crate::delivery::engine::queue::repo_tracked(&*self.store, &target, self.clock.now())
            .await?
        {
            return Err(OwnerMergeError::Unavailable(
                "the repository is not tracked for delivery".into(),
            ));
        }
        let now = self.clock.now();
        let at = now.format(&Rfc3339).unwrap_or_default();
        let run: Vec<i64> = status.run().iter().map(|p| p.number).collect();
        // Every detail first, then the writes top first: the engine acts only on the bottom's
        // request, so a run is live only once its last write (the bottom's) is in, and a
        // failed write takes back the ones before it.
        let mut writes = Vec::with_capacity(status.ready);
        for p in status.run() {
            let s = p.snapshot.as_ref().ok_or_else(|| {
                OwnerMergeError::NotReady(vec![format!("PR #{}: unread", p.number)])
            })?;
            let paths = self.declared_paths(p.task_id).await?;
            let scope = Scope::new(
                &s.change.head_sha,
                &s.change.files,
                s.change.files_complete,
                paths,
            );
            let request = OwnerMerge {
                intent: intent.to_string(),
                run: run.clone(),
                scope,
                at: Some(at.clone()),
                via: via.map(|t| t.to_string()),
            };
            let detail = serde_json::to_value(&request)
                .map_err(|e| OwnerMergeError::Delivery(DeliveryError::BadField(e.to_string())))?;
            writes.push((p.key(&self.engine_host), detail));
        }
        let marks: Vec<_> = writes
            .iter()
            .map(|(key, detail)| EngineMarkWrite {
                key,
                head_sha: OWNER_MERGE_HEAD,
                rule: OWNER_MERGE_RULE,
                detail,
                now,
            })
            .collect();
        let first = marks.first().ok_or(OwnerMergeError::NoStack)?;
        let repo_key = PrKey {
            forge: first.key.forge.clone(),
            host: first.key.host.clone(),
            repo_path: first.key.repo_path.clone(),
            number: REPO_WORK,
        };
        let work = NewEngineWork {
            key: &repo_key,
            reason: WorkReason::Nudge,
            origin: WorkOrigin::Manual,
            origin_detail: None,
            not_before: now,
            now,
        };
        self.store
            .put_engine_mark_and_enqueue(&marks, &work)
            .await
            .map_err(DeliveryError::from)?;
        if let Some(events) = &self.events {
            events
                .emit(crate::events::Event::EngineNudge {
                    repo: status.prs[0].repo.clone(),
                })
                .await;
        }
        if let Some(task) = self.store.get_task(status.task).await.ok().flatten() {
            let list = run
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            let done = format!("You asked Axle to merge {list}");
            let body = format!(
                "{done}{}. Axle merges them bottom first, each once its CI is green after the \
                 one below lands. A push beyond a PR's changes now stops the run and asks you \
                 again.",
                if status.approval_required() {
                    ", approving the high-risk changes"
                } else {
                    ""
                }
            );
            // The run is in once its marks are: a note that cannot be written does not undo it.
            let note = self.system_note(&task, done, body, false);
            match self.store.insert_message(&note, None).await {
                Ok(note) => self.notifier().message_created(&note).await,
                Err(e) => eprintln!("axl: merge request note not written: {e}"),
            }
        }
        Ok(self
            .merge_status(merger, id)
            .await
            .ok()
            .flatten()
            .unwrap_or(status))
    }

    async fn unavailable_for(
        &self,
        merger: Option<&GithubClient>,
        status: &MergeStatus,
    ) -> Result<Option<String>, DeliveryError> {
        let settings =
            crate::service::settings::effective(&*self.store, Some(status.project)).await?;
        let Some(bottom) = self
            .store
            .task_prs(&[status.task])
            .await?
            .into_iter()
            .find(|p| p.number == status.prs.first().map(|p| p.number))
        else {
            return Ok(None);
        };
        Ok(self.unavailable(merger, &bottom, &settings).await)
    }

    /// **Cancel** the run under way on the stack holding task `id`'s PR: its requests are
    /// withdrawn. A request GitHub already accepted is still followed.
    pub async fn cancel_owner_merge(
        &self,
        merger: Option<&GithubClient>,
        id: TaskId,
    ) -> Result<Option<MergeStatus>, OwnerMergeError> {
        let Some(status) = self.merge_status(merger, id).await? else {
            return Err(OwnerMergeError::NoStack);
        };
        let detail = serde_json::json!({
            "intent": null,
            "at": self.clock.now().format(&Rfc3339).unwrap_or_default(),
        });
        for p in status.prs.iter().filter(|p| p.request.is_some()) {
            self.put_owner_mark(&p.key(&self.engine_host), &detail)
                .await?;
        }
        Ok(self.merge_status(merger, id).await?)
    }

    /// **Approve merge** for each high-risk PR of the ready run of the stack holding task
    /// `id`'s PR, for auto-merge to take it (`set_merge_approval`). The PRs approved.
    pub async fn approve_owner_merge(
        &self,
        merger: Option<&GithubClient>,
        id: TaskId,
        fingerprint: &str,
    ) -> Result<Vec<i64>, OwnerMergeError> {
        let status = self
            .merge_status(merger, id)
            .await?
            .filter(|s| !s.prs.is_empty())
            .ok_or(OwnerMergeError::NoStack)?;
        if status.fingerprint != fingerprint {
            return Err(OwnerMergeError::CardChanged);
        }
        let high: Vec<&StackPr> = status.run().iter().filter(|p| p.high).collect();
        if high.is_empty() {
            return Err(OwnerMergeError::NotReady(vec![
                "no PR of the ready run waits on your approval".into(),
            ]));
        }
        let mut done = Vec::new();
        for p in high {
            let Some(task) = self.store.get_task(p.task_id).await? else {
                continue;
            };
            self.set_merge_approval(&task, &p.key(&self.engine_host), true)
                .await?;
            done.push(p.number);
        }
        Ok(done)
    }

    async fn put_owner_mark(
        &self,
        key: &PrKey,
        detail: &serde_json::Value,
    ) -> Result<(), DeliveryError> {
        let mark = EngineMarkWrite {
            key,
            head_sha: OWNER_MERGE_HEAD,
            rule: OWNER_MERGE_RULE,
            detail,
            now: self.clock.now(),
        };
        // The whole detail is replaced: a cancel leaves no run behind.
        if !self.store.put_engine_mark(&mark).await? {
            self.store.update_engine_mark(&mark).await?;
        }
        Ok(())
    }

    /// Task `id`'s declared paths, from its newest `paths_declared` event (as an approval's).
    async fn declared_paths(&self, id: TaskId) -> Result<Vec<String>, DeliveryError> {
        Ok(self
            .store
            .task_events_of_kind(&[id], TaskEventKind::PathsDeclared)
            .await?
            .last()
            .and_then(|e| e.payload.as_ref()?.get("paths")?.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect())
    }
}

/// The newest request mark of PR `number` among `marks`, cancelled or not lapsed alike.
/// The rows `stacks_of` read once for every chain.
#[derive(Clone, Copy)]
struct Reads<'a> {
    marks: &'a [EngineMark],
    snapshots: &'a std::collections::HashMap<PrKey, crate::store::StoredSnapshot>,
    /// The newest `auto_merge` decision on each PR.
    actions: &'a [crate::store::EngineAction],
}

/// Why the bottom of a run stopped, from `a`, its newest auto-merge decision at its head: a
/// removal from the merge queue, or a merge that failed for good. `None`: it is still
/// under way.
fn stopped(a: Option<&crate::store::EngineAction>) -> Option<String> {
    let a = a?;
    let number = a.key.number;
    if a.reason
        .contains("removed from the merge queue at this head")
    {
        return Some(format!(
            "PR #{number} was removed from the merge queue at this head"
        ));
    }
    let merge = matches!(a.action_kind.as_deref(), Some("merge_pr" | "merge_stack"));
    if merge && a.outcome == crate::store::ActionOutcome::Failed {
        return Some(format!("the merge of PR #{number} failed: {}", a.reason));
    }
    None
}

/// The newest `auto_merge` decision on PR `p` (one of `keys`) at its head, in `actions`.
fn newest_auto_merge<'a>(
    actions: &'a [crate::store::EngineAction],
    keys: &[PrKey],
    p: &StackPr,
) -> Option<&'a crate::store::EngineAction> {
    let key = keys.iter().find(|k| k.number == p.number)?;
    actions
        .iter()
        .filter(|a| &a.key == key && a.head_sha.eq_ignore_ascii_case(&p.head))
        .max_by_key(|a| a.last_seen_at)
}

fn requested_of(marks: &[EngineMark], number: i64) -> Option<OwnerMerge> {
    let own: Vec<EngineMark> = marks
        .iter()
        .filter(|m| m.key.number == number)
        .cloned()
        .collect();
    requested(&own)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chains_follow_single_children_from_each_bottom() {
        let prs = [("a", "main"), ("b", "a"), ("c", "b"), ("z", "main")];
        assert_eq!(chains(&prs), vec![vec![0, 1, 2], vec![3]]);
        // Two children: the chain ends below them, and each child starts none.
        let forked = [("a", "main"), ("b", "a"), ("c", "a")];
        assert_eq!(chains(&forked), vec![vec![0]]);
    }
}
