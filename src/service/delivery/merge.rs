//! **Merge PR** on the task page (`delivery.allow_ui_merge`): when a linked PR is ready, and
//! the merge itself, which reads the PR again first and merges only the head Axle judged.
//!
//! Ready means: open, read by GitHub, CI `passing`, GitHub's `mergeable_state` is `clean`
//! (so not a draft, no conflicts, branch rules met), and no open review finding at or above
//! `review.blocking_severity`. The merge goes out with `sha` set to the head whose CI Axle
//! read, so a push in between is refused by GitHub (409) instead of merging untested code.
//!
//! A PR whose base has a merge queue may read `blocked` rather than `clean` while ready, so
//! `blocked` counts as ready when CI and review are otherwise clean. A merge queue refuses
//! custom merge parameters (`sha`, `merge_method`) on the async route, so such a PR is
//! enqueued through GraphQL (`enqueuePullRequest` with `expectedHeadOid`, the head still
//! guarded); an async request the queue refused for its parameters is followed by that
//! enqueue, once.

use time::OffsetDateTime;
use uuid::Uuid;

use super::{DeliveryError, DeliveryService};
use crate::delivery::github::api::{PullRequest, Repository};
use crate::delivery::github::client::{
    AsyncMergeResult, Fetched, GhError, GithubClient, MergeMethod, MergeRefused,
    queue_rejects_merge_params,
};
use crate::delivery::links::RepoRef;
use crate::domain::{
    Actor, CiState, FindingState, Message, PrState, ReviewFinding, ReviewState, Severity, Task,
    TaskEvent, TaskEventKind, TaskId, TaskPr, TaskStatus,
};
use crate::service::settings;
use crate::store::PendingPrMerge;

/// How often the leader checks merge requests GitHub accepted but had not finished.
pub const PENDING_MERGE_CHECK: std::time::Duration = std::time::Duration::from_secs(10);

/// Who asks `merge_pr` for a merge.
#[derive(Debug, Clone, Copy)]
pub enum MergeCaller<'a> {
    /// **Merge PR**: the PR row must be ready (`not_ready` with the project's blocking
    /// severity), and its head is the one merged.
    Ui { pr: &'a TaskPr, cutoff: Severity },
    /// Auto-merge: the rule judged `head` (its gates are the readiness check).
    Engine { head: &'a str },
}

/// Why a PR is not ready to merge from the UI, one sentence each (empty: ready). A queue
/// protected branch may read `blocked`; async merge lets GitHub decide whether to enqueue or
/// merge directly, while CI and requested changes still gate the request. `findings` may
/// span every PR the task holds. Only those left on `pr` count. `stacked_on`: the PR (and
/// its state) whose head branch is `pr`'s base (`DeliveryService::stack_parent`); merging `pr`
/// now would merge it into that branch, not the default one.
pub fn not_ready(
    pr: &TaskPr,
    findings: &[ReviewFinding],
    cutoff: Severity,
    stacked_on: Option<(i64, PrState)>,
) -> Vec<String> {
    let mut why = Vec::new();
    if pr.number.is_none() {
        why.push("The PR is not on GitHub, so Axle cannot merge it.".to_string());
        return why;
    }
    match pr.state {
        PrState::Open => {}
        PrState::Merged => {
            why.push("The PR is already merged.".to_string());
            return why;
        }
        PrState::Closed => {
            why.push("The PR is closed.".to_string());
            return why;
        }
    }
    if let Some((parent, state)) = stacked_on {
        why.push(stack_reason(parent, state));
    }
    if pr.checked_at.is_none() {
        why.push("GitHub has not read the PR yet.".to_string());
        return why;
    }
    match pr.ci_state {
        CiState::Passing => {}
        CiState::Failing => why.push("CI is failing.".to_string()),
        CiState::Pending => why.push("CI is still running.".to_string()),
        CiState::None => why.push("The PR has no CI checks to pass.".to_string()),
    }
    match pr.mergeable.as_deref() {
        Some("clean") => {}
        Some("draft") => why.push("The PR is a draft.".to_string()),
        Some("dirty") => why.push("The PR has merge conflicts.".to_string()),
        Some("blocked") if pr.ci_state == CiState::Passing => {}
        Some("blocked") => why.push("Branch rules block the merge.".to_string()),
        Some("behind") => why.push("The PR is behind its base branch.".to_string()),
        Some("unstable") => why.push("Some checks are not passing.".to_string()),
        _ => why.push("GitHub has not said whether the PR can merge yet.".to_string()),
    }
    if pr.review_state == ReviewState::ChangesRequested {
        why.push("A reviewer requested changes.".to_string());
    }
    let blocking = findings
        .iter()
        .filter(|f| f.repo == pr.repo && pr.number == Some(f.number))
        .filter(|f| f.state == FindingState::Open && f.severity.blocks(cutoff))
        .count();
    if blocking > 0 {
        why.push(format!(
            "{blocking} open review finding{} at {} or above.",
            if blocking == 1 { "" } else { "s" },
            cutoff.as_str()
        ));
    }
    why
}

/// Why a PR whose base is the head branch of PR `parent` (in `state`) cannot merge yet.
fn stack_reason(parent: i64, state: PrState) -> String {
    match state {
        PrState::Open => {
            format!("Stacked on #{parent}, which hasn't merged yet. Merge that one first.")
        }
        PrState::Merged => format!(
            "Stacked on #{parent}, which merged; wait until GitHub retargets this PR to the \
             default branch."
        ),
        PrState::Closed => format!(
            "Stacked on #{parent}, which was closed; retarget this PR to the default branch."
        ),
    }
}

/// Whether the task page offers **Merge PR**, and whether it can be pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOffer {
    /// Why it cannot be pressed now (empty: it can).
    pub not_ready: Vec<String>,
    /// The PR may still be blocked by approvals or other branch rules; GitHub decides
    /// whether the async request can merge or enter the queue.
    pub branch_rules_may_block: bool,
    /// GitHub accepted a merge request that has not finished: the button is disabled while
    /// the background check (`check_pending_merges`) waits for it to end.
    pub pending: bool,
}

/// Why a merge from the UI did not happen.
#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    #[error("Merging from the UI is off for this project (delivery.allow_ui_merge).")]
    Off,
    #[error(
        "Merging from the UI needs a write credential: the GitHub App installed on this \
         repository, a stored merge token, or AXL_GITHUB_TOKEN and AXL_GITHUB_MERGE_TOKEN (set \
         both and restart the server)."
    )]
    NoCredential,
    #[error("This task has no open GitHub pull request to merge.")]
    NoPr,
    #[error("The task is finished; there is nothing to merge.")]
    Finished,
    #[error("Not ready to merge: {}", .0.join(" "))]
    NotReady(Vec<String>),
    #[error(
        "The PR's head moved since Axle read its CI; nothing was merged. Wait for the delivery \
         engine to read the new commit (or press Recheck now), then try again."
    )]
    Stale,
    #[error("GitHub says the PR is not ready ({0}); nothing was merged. Open the PR on GitHub.")]
    GithubNotReady(String),
    #[error("The repository allows no merge method Axle can use; merge it on GitHub.")]
    NoMethod,
    #[error("{0}. Nothing was merged; {hint}", hint = refusal_hint(.0))]
    Refused(MergeRefused),
    #[error("Could not read the PR from GitHub ({0}); nothing was merged. Try again shortly.")]
    Read(GhError),
    #[error(
        "Could not check GitHub's merge request ({0}). Axle checks it again in the background."
    )]
    PendingResult(MergeRefused),
    #[error("A merge request is already pending for this task; Axle checks it in the background.")]
    AlreadyPending,
    #[error(transparent)]
    Delivery(#[from] DeliveryError),
}

fn refusal_hint(r: &MergeRefused) -> std::borrow::Cow<'static, str> {
    use crate::shared::github_capability::{Capability, CredentialKind, fix};
    let hint: &'static str = match r {
        MergeRefused::HeadMoved => {
            "wait for the delivery engine to read the new head, then try again."
        }
        MergeRefused::NotMergeable | MergeRefused::Invalid => {
            "open the PR on GitHub to see what it needs."
        }
        MergeRefused::MethodNotAllowed => "check the repository's enabled merge methods on GitHub.",
        MergeRefused::QueueRequired
        | MergeRefused::QueueRefused
        | MergeRefused::QueuePending(_)
        | MergeRefused::QueueBlocked(_) => {
            "open the PR on GitHub to see what its merge queue needs."
        }
        MergeRefused::Forbidden => {
            return format!(
                "for AXL_GITHUB_MERGE_TOKEN: {}",
                fix(
                    CredentialKind::Token,
                    Capability::ContentsWrite,
                    "this repository",
                    None
                )
            )
            .into();
        }
        MergeRefused::ForbiddenBy { credential } => {
            return format!(
                "{} Or set delivery.write_credential to pat for this project.",
                fix(
                    CredentialKind::from_words(credential),
                    Capability::ContentsWrite,
                    "this repository",
                    None
                )
            )
            .into();
        }
        MergeRefused::NoMergeToken => {
            "install the GitHub App on this repository, store a merge token, or set \
             AXL_GITHUB_MERGE_TOKEN and restart the server."
        }
        MergeRefused::NoAccess => "check the merge token's repository access.",
        MergeRefused::Gh(_) => "try again shortly.",
    };
    hint.into()
}

impl From<crate::store::StoreError> for MergeError {
    fn from(e: crate::store::StoreError) -> Self {
        Self::Delivery(DeliveryError::from(e))
    }
}

/// What a merge did.
#[derive(Debug, Clone)]
pub struct Merged {
    pub number: i64,
    pub method: MergeMethod,
    /// The merge commit, when GitHub said.
    pub sha: Option<String>,
}

/// What enqueueing did: the PR waits in its base branch's merge queue.
#[derive(Debug, Clone)]
pub struct Queued {
    pub number: i64,
    /// Its place in the queue (1: the front), when GitHub said.
    pub position: Option<i64>,
    /// The entry's state (`QUEUED`, `AWAITING_CHECKS`, …), when GitHub said.
    pub state: Option<String>,
}

/// What **Merge PR** did.
#[derive(Debug, Clone)]
pub enum MergeOutcome {
    Merged(Merged),
    /// Added to the merge queue; GitHub merges it later.
    Queued(Queued),
    /// GitHub accepted the merge request, but its background work is not complete yet.
    Pending {
        number: i64,
        uuid: String,
    },
    /// GitHub finished processing the request without merging or enqueuing the PR.
    Failed {
        number: i64,
    },
}

/// What GitHub's single-PR read says of a PR, as its row records it.
fn rest_snapshot(repo: &RepoRef, pr: &PullRequest) -> crate::store::PrSnapshot {
    let state = if pr.merged_at.is_some() {
        crate::domain::PrState::Merged
    } else if pr.state == "closed" {
        crate::domain::PrState::Closed
    } else {
        crate::domain::PrState::Open
    };
    let word = |s: &str| {
        let s = crate::store::cap_chars(s, 32);
        s.bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'_')
            .then_some(s)
    };
    crate::store::PrSnapshot {
        repo: repo.to_string(),
        number: pr.number,
        state,
        title: pr.title.clone(),
        head_ref: crate::store::cap_chars(&pr.head.ref_, 255),
        head_sha: crate::store::cap_chars(&pr.head.sha, 64),
        base_ref: crate::store::cap_chars(&pr.base.ref_, 255),
        default_branch: pr.base.repo.as_ref().map(|r| r.default_branch.clone()),
        merged_at: crate::delivery::github::api::parse_time(pr.merged_at.as_deref()),
        merge_commit_sha: pr
            .merge_commit_sha
            .as_deref()
            .map(|s| crate::store::cap_chars(s, 64)),
        mergeable: pr.mergeable_state.as_deref().and_then(word),
        opened_at: crate::delivery::github::api::parse_time(pr.created_at.as_deref()),
    }
}

impl DeliveryService {
    /// The PR `pr` is stacked on and its state, from what Axle stores (no GitHub read): when
    /// its base is not the repository's default branch, the stack parent
    /// (`landing::parent_of`) among the linked open PRs whose head is that base, else a
    /// recorded finished parent, else an open PR no task links on that head (the engine's
    /// stored snapshots, as its `parents()` falls back to), else an established finished
    /// parent. Once GitHub retargets `pr` to the default branch, there is none. An unlinked
    /// candidate is read again with `merger` (its snapshot may be stale while the engine is
    /// off or failing) and counts only if it is still open on that head; a failed read keeps
    /// the snapshot's word.
    async fn stack_parent(
        &self,
        pr: &TaskPr,
        merger: &GithubClient,
    ) -> Result<Option<(i64, PrState)>, MergeError> {
        let Some(base) = pr.base_ref.clone() else {
            return Ok(None);
        };
        if pr.default_branch.as_deref() == Some(base.as_str()) {
            return Ok(None);
        }
        let known = self
            .store
            .prs_by_heads(&[(pr.repo.clone(), base.clone())])
            .await?;
        let linked: Vec<i64> = known.iter().filter_map(|p| p.number).collect();
        // An open one first: a reused branch's merged PR must not hide a later open one. A
        // finished one counts only as an established parent (recorded by the engine, or an
        // earlier PR of the same task), not a long-lived branch's old PR (`release`).
        let (open, done): (Vec<TaskPr>, Vec<TaskPr>) =
            known.into_iter().partition(|p| p.state == PrState::Open);
        let done: Vec<TaskPr> = done
            .into_iter()
            .filter(|p| {
                p.task_id == pr.task_id
                    || pr
                        .stacked_on
                        .is_some_and(|(t, n)| t == p.task_id && Some(n) == p.number)
            })
            .collect();
        if let Some(p) = super::landing::parent_of(pr, &open) {
            return Ok(p.number.map(|n| (n, p.state)));
        }
        let finished =
            super::landing::parent_of(pr, &done).and_then(|p| Some((p.number?, p.state)));
        let recorded = |n: i64| pr.stacked_on.is_some_and(|(_, r)| r == n);
        if finished.is_some_and(|(n, _)| recorded(n)) {
            return Ok(finished);
        }
        // Highest number first, past any GitHub now reads closed or moved off `base`; the
        // store leaves out snapshots a newer repository read did not list.
        let candidates = self
            .store
            .open_snapshots_by_branch(
                "github",
                &self.engine_host,
                &pr.repo.to_ascii_lowercase(),
                &base,
                crate::store::BranchSide::Head,
            )
            .await?;
        for n in candidates
            .into_iter()
            .map(|s| s.key.number)
            .filter(|n| Some(*n) != pr.number && !linked.contains(n))
        {
            let gone = match RepoRef::parse(&pr.repo) {
                Some(repo) => matches!(
                    merger.get_fresh::<PullRequest>(&repo, &format!("/pulls/{n}")).await,
                    Ok(Fetched::Fresh { body, .. })
                        if body.state != "open" || body.merged_at.is_some() || body.head.ref_ != base
                ),
                None => false,
            };
            if !gone {
                return Ok(Some((n, PrState::Open)));
            }
        }
        Ok(finished)
    }

    /// A pending request is checked for its original PR even if the engine has since moved the
    /// task or its stack ahead. A new merge uses the first open GitHub PR in stack order.
    async fn mergeable_pr(
        &self,
        task: &Task,
        pending: Option<&PendingPrMerge>,
    ) -> Result<Option<TaskPr>, MergeError> {
        if pending.is_none() && matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Ok(None);
        }
        Ok(self
            .store
            .task_prs(&[task.id])
            .await?
            .into_iter()
            .find(|pr| match pending {
                Some(request) => pr.url == request.pr_url,
                None => pr.number.is_some() && pr.state == PrState::Open,
            }))
    }

    /// Whether the task page shows **Merge PR** for `task`: the project allows it, a merge
    /// credential exists (`merger`), and the task has a pending request or can submit a new
    /// one. `None` hides it. The offer says why it is disabled, if it is.
    pub async fn merge_offer(
        &self,
        task: &Task,
        merger: Option<&GithubClient>,
    ) -> Result<Option<MergeOffer>, MergeError> {
        let effective = settings::effective(&*self.store, Some(task.project_id)).await?;
        if !effective.allow_ui_merge() {
            return Ok(None);
        }
        let pending = self.store.pending_pr_merge(task.id).await?;
        let Some(pr) = self.mergeable_pr(task, pending.as_ref()).await? else {
            return Ok(None);
        };
        let Some(merger) = merger else {
            return Ok(None);
        };
        let Some(repo) = RepoRef::parse(&pr.repo) else {
            return Ok(None);
        };
        if !merger.can_merge(&repo).await {
            return Ok(None);
        }
        if pending.is_some() {
            return Ok(Some(MergeOffer {
                not_ready: Vec::new(),
                branch_rules_may_block: false,
                pending: true,
            }));
        }
        let findings = self.store.review_findings(task.id).await?;
        let parent = self.stack_parent(&pr, merger).await?;
        let mut reasons = not_ready(&pr, &findings, effective.blocking_severity(), parent);
        if merger.is_github_enterprise_server()
            && pr.mergeable.as_deref() == Some("blocked")
            && pr.ci_state == CiState::Passing
            && let Some(base) = pr.base_ref.as_deref()
            && !merger
                .has_merge_queue(&repo, base)
                .await
                .map_err(MergeError::Read)?
        {
            reasons.push("Branch rules block the merge.".into());
        }
        Ok(Some(MergeOffer {
            not_ready: reasons,
            branch_rules_may_block: pr.mergeable.as_deref() == Some("blocked")
                && pr.ci_state == CiState::Passing,
            pending: false,
        }))
    }

    /// Requests an async merge for `id`'s PR. GitHub applies the branch's merge rules and
    /// either merges directly or enqueues according to `merge_action: default`. A pending
    /// request is checked once by UUID, then reported as pending if it is still running.
    pub async fn merge_from_ui(
        &self,
        id: TaskId,
        merger: Option<&GithubClient>,
    ) -> Result<MergeOutcome, MergeError> {
        self.merge_or_check(id, merger, true)
            .await?
            .ok_or(MergeError::NoPr)
    }

    /// Checks `id`'s pending merge request by UUID, as **Merge PR** would, and records how it
    /// ended. Never submits a new request: `None` when the task has no pending request.
    pub async fn check_pending_merge(
        &self,
        id: TaskId,
        merger: Option<&GithubClient>,
    ) -> Result<Option<MergeOutcome>, MergeError> {
        self.merge_or_check(id, merger, false).await
    }

    /// One pass of the background check: every pending merge request is checked once
    /// (`check_pending_merge`). A failed check is logged and tried again on the next pass.
    pub async fn check_pending_merges(
        &self,
        merger: Option<&GithubClient>,
    ) -> Result<(), crate::store::StoreError> {
        if merger.is_none() {
            return Ok(());
        }
        for id in self.store.pending_pr_merge_tasks().await? {
            match self.check_pending_merge(id, merger).await {
                Ok(_) => {}
                // Nothing GitHub can answer until the owner gives a merge credential.
                Err(MergeError::NoCredential) => {}
                Err(e) => eprintln!("axl: checking the pending merge of task {id} failed: {e}"),
            }
        }
        Ok(())
    }

    /// Runs `check_pending_merges` every [`PENDING_MERGE_CHECK`] until `term` fires, so a
    /// merge request GitHub accepted from **Merge PR** ends without another click.
    pub async fn run_pending_merge_checks(
        self: std::sync::Arc<Self>,
        merger: Option<std::sync::Arc<GithubClient>>,
        term: crate::http::Shutdown,
    ) {
        let Some(merger) = merger else {
            return;
        };
        let mut every = tokio::time::interval(PENDING_MERGE_CHECK);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = every.tick() => {
                    if let Err(e) = self.check_pending_merges(Some(&merger)).await {
                        eprintln!("axl: pending merge check failed: {e}");
                    }
                }
                () = term.wait() => break,
            }
        }
    }

    /// `submit`: **Merge PR** (a new request when none is pending); otherwise only a pending
    /// request is checked, and `None` says there was none.
    async fn merge_or_check(
        &self,
        id: TaskId,
        merger: Option<&GithubClient>,
        submit: bool,
    ) -> Result<Option<MergeOutcome>, MergeError> {
        let lock = id.as_uuid().as_u128() as usize % self.merge_locks.len();
        let _guard = self.merge_locks[lock].lock().await;
        // Every replica on the database: one submission per task at a time, so two clicks
        // on two replicas cannot both see no pending request and both merge.
        let _cluster = self
            .store
            .cluster_lock(crate::store::ClusterLock::UiMerge, &[id.to_string()])
            .await?;
        let task = self.store.get_task(id).await?.ok_or(DeliveryError::from(
            crate::service::tasks::TaskError::NotFound,
        ))?;
        let pending = self.store.pending_pr_merge(id).await?;
        if pending.is_none() && !submit {
            return Ok(None);
        }
        if pending.is_none() && matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(MergeError::Finished);
        }
        let effective = settings::effective(&*self.store, Some(task.project_id)).await?;
        // The setting gates new requests; one GitHub already accepted is still followed.
        if !effective.allow_ui_merge() && pending.is_none() {
            return Err(MergeError::Off);
        }
        let pr = self
            .mergeable_pr(&task, pending.as_ref())
            .await?
            .ok_or(MergeError::NoPr)?;
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Err(MergeError::NoPr);
        };
        let merger = merger.ok_or(MergeError::NoCredential)?;
        if !merger.can_merge(&repo).await {
            return Err(MergeError::NoCredential);
        }
        let (head, method, initial_result) = if let Some(pending) = pending {
            let head = pending.head_sha;
            let method = pending.method;
            (
                head.clone(),
                Some(method),
                AsyncMergeResult::Pending {
                    uuid: pending.uuid,
                    merge_method: Some(method),
                    expected_head_sha: Some(head),
                },
            )
        } else {
            let (attempted_head, attempted_method, result) = self
                .submit_merge_request(merger, &repo, &pr, number, effective.blocking_severity())
                .await?;
            let (head, method) = if let AsyncMergeResult::Pending {
                uuid,
                merge_method,
                expected_head_sha,
            } = &result
            {
                let (Some(method), Some(head)) = (*merge_method, expected_head_sha.as_ref()) else {
                    return Err(MergeError::Read(GhError::Decode));
                };
                let pending = PendingPrMerge {
                    pr_url: pr.url.clone(),
                    uuid: uuid.clone(),
                    head_sha: head.clone(),
                    method,
                };
                if !self.store.start_pr_merge(id, &pending).await? {
                    return Err(MergeError::AlreadyPending);
                }
                let note = self.system_note(
                    &task,
                    format!("Merge requested for PR #{number}"),
                    format!(
                        "Merge requested from the UI for #{number}; GitHub is still processing \
                         it."
                    ),
                    false,
                );
                let note = self.store.insert_message(&note, None).await?;
                self.notifier().message_created(&note).await;
                (head.clone(), Some(method))
            } else {
                (attempted_head, attempted_method)
            };
            (head, method, result)
        };
        let (result, pending_uuid) = match initial_result {
            AsyncMergeResult::Pending { uuid, .. } => {
                let result = match merger.async_merge_result(&repo, number, &uuid).await {
                    Ok(result) => result,
                    Err(MergeRefused::Gh(GhError::NotFound)) => {
                        return self
                            .reconcile_expired_pending(
                                &task,
                                &pr,
                                merger,
                                &repo,
                                number,
                                &uuid,
                                &head,
                                method.unwrap_or(MergeMethod::Merge),
                            )
                            .await
                            .map(Some);
                    }
                    Err(error) => return Err(MergeError::PendingResult(error)),
                };
                (result, Some(uuid))
            }
            result => (result, None),
        };
        // The base merges through its merge queue, which refused the request's merge
        // parameters: enqueued instead, once, at the head the request guarded. Should that
        // fail too, the request is recorded as failed (so the next press starts afresh).
        let result = match self
            .enqueue_after_params_refused(
                merger,
                &repo,
                number,
                &head,
                &result,
                Some((&task, &pr, effective.blocking_severity())),
            )
            .await
        {
            None => result,
            Some(Ok(queued)) => queued,
            Some(Err(error)) => {
                let event = TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at: self.clock.now(),
                    actor: Actor::Human,
                    kind: TaskEventKind::MergeFailedFromUi,
                    note: Some(format!(
                        "GitHub's merge queue takes no merge parameters, and PR #{number} \
                         could not be added to it"
                    )),
                    payload: Some(serde_json::json!({ "number": number, "head_sha": head })),
                };
                self.record_merge_outcome(&task, &event, None, pending_uuid.as_deref())
                    .await?;
                return Err(error);
            }
        };
        Ok(Some(match result {
            AsyncMergeResult::Merged { sha } => {
                let merged = Merged {
                    number,
                    // Only the async route merges, and it always names its method.
                    method: method.unwrap_or(MergeMethod::Merge),
                    sha: sha.filter(|s| {
                        !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                    }),
                };
                self.record_ui_merge(&task, &pr, &head, &merged, pending_uuid.as_deref())
                    .await?;
                self.refresh_merged(merger, &repo, number).await;
                MergeOutcome::Merged(merged)
            }
            AsyncMergeResult::Enqueued { state, position } => {
                let queued = Queued {
                    number,
                    position: position.filter(|p| *p > 0),
                    state: state.filter(|s| {
                        !s.is_empty()
                            && s.len() <= 32
                            && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                    }),
                };
                self.record_ui_enqueue(&task, &pr, &head, &queued, pending_uuid.as_deref())
                    .await?;
                MergeOutcome::Queued(queued)
            }
            AsyncMergeResult::Pending { uuid, .. } => MergeOutcome::Pending { number, uuid },
            AsyncMergeResult::Failed { message } => {
                let event = TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at: self.clock.now(),
                    actor: Actor::Human,
                    kind: TaskEventKind::MergeFailedFromUi,
                    note: Some(format!(
                        "GitHub could not merge PR #{number}: {}",
                        crate::mcp::defuse(&crate::store::cap_chars(&message, 300))
                    )),
                    payload: Some(serde_json::json!({ "number": number, "head_sha": head })),
                };
                self.record_merge_outcome(&task, &event, None, pending_uuid.as_deref())
                    .await?;
                MergeOutcome::Failed { number }
            }
        }))
    }

    /// GitHub retains async merge results for only 24 hours. A 404 therefore means the UUID
    /// cannot be checked anymore, not that its merge failed. Read the PR and its queue entry
    /// before clearing the UUID so a completed merge or a live queue entry is recorded rather
    /// than submitting a duplicate request. Any failed reconciliation leaves the UUID intact.
    #[allow(clippy::too_many_arguments)]
    async fn reconcile_expired_pending(
        &self,
        task: &Task,
        pr: &TaskPr,
        merger: &GithubClient,
        repo: &RepoRef,
        number: i64,
        uuid: &str,
        head: &str,
        method: MergeMethod,
    ) -> Result<MergeOutcome, MergeError> {
        let live: PullRequest = match merger
            .get_fresh(repo, &format!("/pulls/{number}"))
            .await
            .map_err(MergeError::Read)?
        {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => return Err(MergeError::Read(GhError::Unexpected(304))),
        };
        self.apply_change(&rest_snapshot(repo, &live)).await?;

        if live.merged_at.is_some() {
            let merged = Merged {
                number,
                method,
                sha: live.merge_commit_sha.filter(|s| {
                    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                }),
            };
            self.record_ui_merge(task, pr, head, &merged, Some(uuid))
                .await?;
            self.refresh_merged(merger, repo, number).await;
            return Ok(MergeOutcome::Merged(merged));
        }

        if live.state == "open" {
            if let Some(state) = merger
                .pr_merge_queue_state(repo, number)
                .await
                .map_err(MergeError::Read)?
            {
                let queued = Queued {
                    number,
                    position: None,
                    state: (!state.is_empty() && state.len() <= 32)
                        .then_some(state)
                        .filter(|s| s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')),
                };
                self.record_ui_enqueue(task, pr, head, &queued, Some(uuid))
                    .await?;
                return Ok(MergeOutcome::Queued(queued));
            }
        } else if live.state != "closed" {
            // Do not discard the UUID if GitHub returns a state Axle does not understand.
            return Err(MergeError::Read(GhError::Decode));
        }

        let event = TaskEvent {
            id: Uuid::now_v7(),
            task_id: task.id,
            at: self.clock.now(),
            actor: Actor::Human,
            kind: TaskEventKind::MergeFailedFromUi,
            note: Some(format!("GitHub's merge request for PR #{number} expired")),
            payload: Some(serde_json::json!({ "number": number, "head_sha": head })),
        };
        self.record_merge_outcome(task, &event, None, Some(uuid))
            .await?;
        Ok(MergeOutcome::Failed { number })
    }

    async fn submit_merge_request(
        &self,
        merger: &GithubClient,
        repo: &RepoRef,
        pr: &TaskPr,
        number: i64,
        cutoff: Severity,
    ) -> Result<(String, Option<MergeMethod>, AsyncMergeResult), MergeError> {
        self.merge_pr(merger, repo, number, MergeCaller::Ui { pr, cutoff }, false)
            .await
    }

    /// GitHub finished an async request as `failed` because the base merges through its
    /// merge queue, which takes no custom merge parameters: the PR at `head` is enqueued
    /// instead, once (GraphQL, the head still guarded). `None`: the failure was another.
    /// `ui`: a **Merge PR** request, whose task must still be open and whose PR row must
    /// still be ready at `head` (the task, CI or a review finding can change while a request
    /// is pending) before a new request goes.
    pub(crate) async fn enqueue_after_params_refused(
        &self,
        merger: &GithubClient,
        repo: &RepoRef,
        number: i64,
        head: &str,
        result: &AsyncMergeResult,
        ui: Option<(&Task, &TaskPr, Severity)>,
    ) -> Option<Result<AsyncMergeResult, MergeError>> {
        let AsyncMergeResult::Failed { message } = result else {
            return None;
        };
        if !queue_rejects_merge_params(message) {
            return None;
        }
        if let Some((task, pr, cutoff)) = ui {
            if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
                return Some(Err(MergeError::Finished));
            }
            // The enqueue is a new request: Merge PR turned off since stops it.
            match settings::effective(&*self.store, Some(task.project_id)).await {
                Ok(e) if !e.allow_ui_merge() => return Some(Err(MergeError::Off)),
                Ok(_) => {}
                Err(e) => return Some(Err(e.into())),
            }
            if pr.head_sha.as_deref() != Some(head) {
                return Some(Err(MergeError::Stale));
            }
            let findings = match self.store.review_findings(pr.task_id).await {
                Ok(f) => f,
                Err(e) => return Some(Err(e.into())),
            };
            let parent = match self.stack_parent(pr, merger).await {
                Ok(p) => p,
                Err(e) => return Some(Err(e)),
            };
            let why = not_ready(pr, &findings, cutoff, parent);
            if !why.is_empty() {
                return Some(Err(MergeError::NotReady(why)));
            }
        }
        Some(
            self.merge_pr(merger, repo, number, MergeCaller::Engine { head }, true)
                .await
                .map(|(_, _, r)| r),
        )
    }

    /// Requests the merge of PR `number` at the head the caller judged, for **Merge PR** or
    /// for auto-merge. GitHub's view is read again first, and nothing is sent unless the PR is
    /// open, not a draft and still at that head (`Stale` otherwise); the request pins the
    /// head (`sha`, or the queue's `expectedHeadOid`), so a push in between is refused, and
    /// tries the repository's merge methods in order (`MergeMethod::candidates`), enqueueing
    /// where GitHub says the base requires its merge queue. Never an admin merge.
    ///
    /// A PR GitHub reads as `blocked` is asked about its base's merge queue first: with one,
    /// it is enqueued through GraphQL (`enqueuePullRequest` with `expectedHeadOid`), since
    /// GitHub refuses custom merge parameters (`sha`, `merge_method`) on a queue's async
    /// request. Without one, the UI lets GitHub's async route decide (approvals may still
    /// clear) and the engine does not merge. `via_queue`: the base is known to merge through
    /// its queue (an earlier request's parameters were refused for it), so the PR is enqueued
    /// without asking. On a stacked PR (a GitHub stack), the request merges every member up
    /// to and including `number`.
    ///
    /// The method is `None` for an enqueue through GraphQL: the queue merges with its own.
    pub async fn merge_pr(
        &self,
        merger: &GithubClient,
        repo: &RepoRef,
        number: i64,
        caller: MergeCaller<'_>,
        via_queue: bool,
    ) -> Result<(String, Option<MergeMethod>, AsyncMergeResult), MergeError> {
        let head = match caller {
            MergeCaller::Ui { pr, cutoff } => {
                let findings = self.store.review_findings(pr.task_id).await?;
                // A finished parent is judged below, against the base GitHub reads now: the
                // stored one may predate the retarget to the default branch.
                let parent = self
                    .stack_parent(pr, merger)
                    .await?
                    .filter(|(_, state)| *state == PrState::Open);
                let why = not_ready(pr, &findings, cutoff, parent);
                if !why.is_empty() {
                    return Err(MergeError::NotReady(why));
                }
                pr.head_sha.clone().ok_or(MergeError::Stale)?
            }
            MergeCaller::Engine { head } => head.to_string(),
        };
        let engine = matches!(caller, MergeCaller::Engine { .. });

        // GitHub's view now, not the last poll's.
        let live: PullRequest = match merger
            .get_fresh(repo, &format!("/pulls/{number}"))
            .await
            .map_err(MergeError::Read)?
        {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => return Err(MergeError::Read(GhError::Unexpected(304))),
        };
        if live.state != "open" || live.merged_at.is_some() {
            // Record what GitHub says, so the next attempt selects the stack's next open PR.
            self.apply_change(&rest_snapshot(repo, &live)).await?;
            return Err(MergeError::GithubNotReady("it is no longer open".into()));
        }
        if live.head.sha != head {
            return Err(MergeError::Stale);
        }
        // The stack check again, on the base GitHub would merge into now (the PR may have
        // been retargeted since the last poll). A refusal records GitHub's view for the page.
        if let MergeCaller::Ui { pr, .. } = caller {
            let mut now = pr.clone();
            now.base_ref = Some(live.base.ref_.clone());
            now.default_branch = live.base.repo.as_ref().map(|r| r.default_branch.clone());
            if let Some((parent, state)) = self.stack_parent(&now, merger).await? {
                self.apply_change(&rest_snapshot(repo, &live)).await?;
                return Err(MergeError::NotReady(vec![stack_reason(parent, state)]));
            }
        }
        if live.draft {
            return Err(MergeError::GithubNotReady("it is a draft".into()));
        }
        // The UI on github.com sends a PR whose base has no merge queue (or whose queue
        // could not be read) to GitHub's async route, which decides; the engine and GHES do
        // not merge a block they cannot name.
        let async_decides = !engine && !merger.is_github_enterprise_server();
        let mut queue = via_queue;
        match live.mergeable_state.as_deref() {
            Some("clean") => {}
            Some("blocked") if via_queue => {}
            Some("blocked") => match merger.has_merge_queue(repo, &live.base.ref_).await {
                Ok(true) => queue = true,
                Ok(false) | Err(_) if async_decides => {}
                Ok(false) => {
                    return Err(MergeError::GithubNotReady(
                        "branch rules block the merge".into(),
                    ));
                }
                Err(e) => return Err(MergeError::Read(e)),
            },
            other => {
                return Err(MergeError::GithubNotReady(format!(
                    "mergeable state {}",
                    other.unwrap_or("unknown")
                )));
            }
        }
        // A queue takes a bare enqueue only; GraphQL's keeps the head guard.
        if queue {
            let queued = self.enqueue_for_ui(merger, repo, &head, &live).await?;
            return Ok((head, None, queued));
        }
        // The merge settings are read with the merge token: GitHub may leave them out for a
        // read-only token.
        let allowed: Repository = match merger
            .get_fresh_for_merge(repo, "")
            .await
            .map_err(MergeError::Read)?
        {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => return Err(MergeError::Read(GhError::Unexpected(304))),
        };
        // Prefer merge commit, then squash, then rebase among the methods GitHub permits.
        let candidates = MergeMethod::candidates(&allowed);
        for (index, candidate) in candidates.iter().copied().enumerate() {
            match merger.merge_async(repo, number, &head, candidate).await {
                Ok(accepted) => return Ok((head, Some(candidate), accepted)),
                Err(MergeRefused::MethodNotAllowed) if index + 1 < candidates.len() => continue,
                Err(MergeRefused::QueueRequired) => {
                    let queued = self.enqueue_for_ui(merger, repo, &head, &live).await?;
                    return Ok((head, None, queued));
                }
                Err(error) => return Err(MergeError::Refused(error)),
            }
        }
        Err(MergeError::NoMethod)
    }

    /// Enqueues only after a blocked GHES PR's base queue was confirmed or its sync endpoint
    /// explicitly reported that the branch requires a queue.
    async fn enqueue_for_ui(
        &self,
        merger: &GithubClient,
        repo: &RepoRef,
        head: &str,
        live: &PullRequest,
    ) -> Result<AsyncMergeResult, MergeError> {
        let node_id = live
            .node_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .ok_or(MergeError::Refused(MergeRefused::QueueRefused))?;
        let entry = merger
            .enqueue(repo, node_id, head)
            .await
            .map_err(MergeError::Refused)?;
        Ok(AsyncMergeResult::Enqueued {
            state: entry.state.filter(|state| {
                !state.is_empty()
                    && state.len() <= 32
                    && state.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
            }),
            position: entry.position.filter(|position| *position > 0),
        })
    }

    /// The history event and the thread note of an enqueue from the UI.
    async fn record_ui_enqueue(
        &self,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        q: &Queued,
        pending_uuid: Option<&str>,
    ) -> Result<(), MergeError> {
        let now: OffsetDateTime = self.clock.now();
        let place = q
            .position
            .map(|p| format!(" at position {p}"))
            .unwrap_or_default();
        let event = TaskEvent {
            id: Uuid::now_v7(),
            task_id: task.id,
            at: now,
            actor: Actor::Human,
            kind: TaskEventKind::QueuedFromUi,
            note: Some(format!(
                "Added PR #{} to the merge queue from the task page{place}",
                q.number
            )),
            payload: Some(serde_json::json!({
                "number": q.number,
                "head_sha": head,
                "position": q.position,
                "state": q.state,
            })),
        };
        let note = self.system_note(
            task,
            format!(
                "PR #{} added to the merge queue from the task page",
                q.number
            ),
            format!(
                "The human pressed Merge PR for PR #{} ({}); its base branch requires a merge \
                 queue, so Axle added it to the queue{place}. GitHub merges it once the \
                 queue's checks pass, and Axle records the Merged stage when the delivery engine \
                 reads the merge.",
                q.number, pr.url,
            ),
            false,
        );
        self.record_merge_outcome(task, &event, Some(&note), pending_uuid)
            .await
    }

    /// Reads the PR just merged and records its row (state, merge commit) now; the engine's
    /// `stage_merged` rule moves the stage on its next pass (the UI nudges it). A failed read
    /// leaves it to the engine's observation.
    async fn refresh_merged(&self, merger: &GithubClient, repo: &RepoRef, number: i64) {
        let read = merger.get_fresh(repo, &format!("/pulls/{number}")).await;
        if let Ok(Fetched::Fresh { body, .. }) = read {
            let body: PullRequest = body;
            // The merge happened: a failed write is not the human's error, and the engine
            // records it when it observes the PR.
            let _ = self.apply_change(&rest_snapshot(repo, &body)).await;
        }
    }

    /// The history event and the thread note of a merge from the UI.
    async fn record_ui_merge(
        &self,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        m: &Merged,
        pending_uuid: Option<&str>,
    ) -> Result<(), MergeError> {
        let now: OffsetDateTime = self.clock.now();
        let how = match m.method {
            MergeMethod::Merge => "a merge commit",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
        };
        let event = TaskEvent {
            id: Uuid::now_v7(),
            task_id: task.id,
            at: now,
            actor: Actor::Human,
            kind: TaskEventKind::MergedFromUi,
            note: Some(format!(
                "Merged PR #{} from the task page ({how})",
                m.number
            )),
            payload: Some(serde_json::json!({
                "number": m.number,
                "head_sha": head,
                "method": m.method.as_str(),
                "sha": m.sha,
            })),
        };
        let note = self.system_note(
            task,
            format!("PR #{} merged from the task page", m.number),
            format!(
                "The human merged PR #{} ({}) from the task page with {how}{}. Axle records \
                 the Merged stage when the delivery engine reads the merge.",
                m.number,
                pr.url,
                m.sha
                    .as_deref()
                    .map(|s| format!(", merge commit {}", &s[..s.len().min(12)]))
                    .unwrap_or_default()
            ),
            false,
        );
        self.record_merge_outcome(task, &event, Some(&note), pending_uuid)
            .await
    }

    async fn record_merge_outcome(
        &self,
        task: &Task,
        event: &TaskEvent,
        note: Option<&Message>,
        pending_uuid: Option<&str>,
    ) -> Result<(), MergeError> {
        if self
            .store
            .finish_pr_merge(event, note, pending_uuid)
            .await?
        {
            if let Some(note) = note {
                self.notifier().message_created(note).await;
            }
            self.notifier().changed(task, event.kind).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PrLinkedBy;
    use time::macros::datetime;

    fn pr() -> TaskPr {
        TaskPr {
            task_id: TaskId::new(),
            project_id: crate::domain::ProjectId::new(),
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
            checked_at: Some(datetime!(2026-11-28 10:00 UTC)),
            mergeable: Some("clean".into()),
            review_state: ReviewState::Approved,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 1,
            review_marks: Default::default(),
            linked_at: datetime!(2026-11-28 09:00 UTC),
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
            merge_queue: None,
        }
    }

    fn finding(severity: Severity, state: FindingState) -> ReviewFinding {
        ReviewFinding {
            task_id: TaskId::new(),
            repo: "acme/web".into(),
            number: 12,
            comment_id: 1,
            severity,
            state,
            author: "codex".into(),
            title: "x".into(),
            path: None,
            line: None,
            url: None,
            created_at: datetime!(2026-11-28 10:00 UTC),
            updated_at: datetime!(2026-11-28 10:00 UTC),
        }
    }

    #[test]
    fn ready_needs_ci_clean_and_no_blocking_findings() {
        assert!(not_ready(&pr(), &[], Severity::P2, None).is_empty());
        let open_p3 = finding(Severity::P3, FindingState::Open);
        let answered_p1 = finding(Severity::P1, FindingState::Answered);
        assert!(not_ready(&pr(), &[open_p3.clone(), answered_p1], Severity::P2, None).is_empty());
        let open_p1 = finding(Severity::P1, FindingState::Open);
        assert_eq!(
            not_ready(&pr(), &[open_p1.clone(), open_p1], Severity::P2, None),
            ["2 open review findings at P2 or above."]
        );
        assert_eq!(
            not_ready(&pr(), &[open_p3], Severity::P3, None),
            ["1 open review finding at P3 or above."]
        );
        let draft = TaskPr {
            mergeable: Some("draft".into()),
            ci_state: CiState::Pending,
            ..pr()
        };
        assert_eq!(
            not_ready(&draft, &[], Severity::P2, None),
            ["CI is still running.", "The PR is a draft."]
        );
        let unread = TaskPr {
            checked_at: None,
            ..pr()
        };
        assert_eq!(
            not_ready(&unread, &[], Severity::P2, None),
            ["GitHub has not read the PR yet."]
        );
        let none = TaskPr {
            ci_state: CiState::None,
            mergeable: None,
            ..pr()
        };
        assert_eq!(not_ready(&none, &[], Severity::P2, None).len(), 2);
    }

    #[test]
    fn blocked_is_ready_only_behind_a_merge_queue() {
        let blocked = TaskPr {
            mergeable: Some("blocked".into()),
            ..pr()
        };
        assert!(not_ready(&blocked, &[], Severity::P2, None).is_empty());
        let failing = TaskPr {
            ci_state: CiState::Failing,
            ..blocked.clone()
        };
        assert_eq!(
            not_ready(&failing, &[], Severity::P2, None),
            ["CI is failing.", "Branch rules block the merge."]
        );
        let changes = TaskPr {
            review_state: ReviewState::ChangesRequested,
            ..blocked.clone()
        };
        assert_eq!(
            not_ready(&changes, &[], Severity::P2, None),
            ["A reviewer requested changes."]
        );
        let open_p1 = finding(Severity::P1, FindingState::Open);
        assert_eq!(
            not_ready(&blocked, &[open_p1], Severity::P2, None),
            ["1 open review finding at P2 or above."]
        );
    }

    #[test]
    fn a_pr_stacked_on_an_open_parent_waits_for_it() {
        assert_eq!(
            not_ready(&pr(), &[], Severity::P2, Some((458, PrState::Open))),
            ["Stacked on #458, which hasn't merged yet. Merge that one first."]
        );
        let failing = TaskPr {
            ci_state: CiState::Failing,
            ..pr()
        };
        assert_eq!(
            not_ready(&failing, &[], Severity::P2, Some((458, PrState::Open))),
            [
                "Stacked on #458, which hasn't merged yet. Merge that one first.",
                "CI is failing."
            ]
        );
        // A merged PR says only that.
        let merged = TaskPr {
            state: PrState::Merged,
            ..pr()
        };
        assert_eq!(
            not_ready(&merged, &[], Severity::P2, Some((458, PrState::Open))),
            ["The PR is already merged."]
        );
        // The parent merged but this PR still targets its branch: not yet.
        assert_eq!(
            not_ready(&pr(), &[], Severity::P2, Some((458, PrState::Merged))),
            [
                "Stacked on #458, which merged; wait until GitHub retargets this PR to the \
                 default branch."
            ]
        );
    }

    #[test]
    fn findings_on_other_prs_do_not_block() {
        let other_number = ReviewFinding {
            number: 11,
            ..finding(Severity::P1, FindingState::Open)
        };
        let other_repo = ReviewFinding {
            repo: "acme/api".into(),
            ..finding(Severity::P1, FindingState::Open)
        };
        assert!(not_ready(&pr(), &[other_number, other_repo], Severity::P2, None).is_empty());
    }

    #[test]
    fn methods_in_preference_order() {
        use MergeMethod::{Merge, Rebase, Squash};
        let repo = |m, s, r| Repository {
            allow_merge_commit: m,
            allow_squash_merge: s,
            allow_rebase_merge: r,
        };
        let t = Some(true);
        let f = Some(false);
        assert_eq!(
            MergeMethod::candidates(&repo(t, t, t)),
            [Merge, Squash, Rebase]
        );
        assert_eq!(MergeMethod::candidates(&repo(f, t, t)), [Squash, Rebase]);
        assert_eq!(MergeMethod::candidates(&repo(f, f, t)), [Rebase]);
        assert!(MergeMethod::candidates(&repo(f, f, f)).is_empty());
        // Left out: tried, in order; never one GitHub says is off.
        assert_eq!(
            MergeMethod::candidates(&repo(None, None, None)),
            [Merge, Squash, Rebase]
        );
        assert_eq!(MergeMethod::candidates(&repo(f, None, t)), [Squash, Rebase]);
    }
}
