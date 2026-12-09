//! **Merge PR** on the task page (`delivery.allow_ui_merge`): when a linked PR is ready, and
//! the merge itself, which reads the PR again first and merges only the head Axle judged.
//!
//! Ready means: open, read by GitHub, CI `passing`, GitHub's `mergeable_state` is `clean`
//! (so not a draft, no conflicts, branch rules met), and no open review finding at or above
//! `review.blocking_severity`. The merge goes out with `sha` set to the head whose CI Axle
//! read, so a push in between is refused by GitHub (409) instead of merging untested code.
//!
//! The async merge API applies branch rules and selects direct merge or the merge queue via
//! `merge_action: default`. Such a PR may read `blocked` rather than `clean` while ready, so
//! `blocked` counts as ready when CI and review are otherwise clean.

use time::OffsetDateTime;
use uuid::Uuid;

use super::{DeliveryError, DeliveryService};
use crate::delivery::github::api::{PullRequest, Repository};
use crate::delivery::github::client::{
    AsyncMergeResult, Fetched, GhError, GithubClient, MergeMethod, MergeRefused,
};
use crate::delivery::links::RepoRef;
use crate::domain::{
    Actor, CiState, FindingState, Message, PrState, ReviewFinding, ReviewState, Severity, Task,
    TaskEvent, TaskEventKind, TaskId, TaskPr, TaskStatus,
};
use crate::service::settings;
use crate::store::PendingPrMerge;

/// Why a PR is not ready to merge from the UI, one sentence each (empty: ready). A queue
/// protected branch may read `blocked`; async merge lets GitHub decide whether to enqueue or
/// merge directly, while CI and requested changes still gate the request. `findings` may
/// span every PR the task holds. Only those left on `pr` count.
pub fn not_ready(pr: &TaskPr, findings: &[ReviewFinding], cutoff: Severity) -> Vec<String> {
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

/// Whether the task page offers **Merge PR**, and whether it can be pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOffer {
    /// Why it cannot be pressed now (empty: it can).
    pub not_ready: Vec<String>,
    /// The PR may still be blocked by approvals or other branch rules; GitHub decides
    /// whether the async request can merge or enter the queue.
    pub branch_rules_may_block: bool,
    /// The next click checks the accepted request's status.
    pub pending: bool,
}

/// Why a merge from the UI did not happen.
#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    #[error("Merging from the UI is off for this project (delivery.allow_ui_merge).")]
    Off,
    #[error(
        "Merging from the UI needs AXL_GITHUB_TOKEN and AXL_GITHUB_MERGE_TOKEN; restart the \
         server with both set."
    )]
    NoCredential,
    #[error("This task has no open GitHub pull request to merge.")]
    NoPr,
    #[error("The task is finished; there is nothing to merge.")]
    Finished,
    #[error("Not ready to merge: {}", .0.join(" "))]
    NotReady(Vec<String>),
    #[error(
        "The PR's head moved since Axle read its CI; nothing was merged. Wait for the poller \
         to read the new commit (or press Recheck now), then try again."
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
    #[error("Could not check GitHub's merge request ({0}). Press Merge PR to check again.")]
    PendingResult(MergeRefused),
    #[error("A merge request is already pending for this task. Press Merge PR to check it.")]
    AlreadyPending,
    #[error(
        "The stack's PR or its head changed since auto-merge checked it; nothing was merged. \
         The next poll checks it again."
    )]
    Moved,
    #[error(transparent)]
    Delivery(#[from] DeliveryError),
}

fn refusal_hint(r: &MergeRefused) -> &'static str {
    match r {
        MergeRefused::HeadMoved => "wait for the poller to read the new head, then try again.",
        MergeRefused::NotMergeable | MergeRefused::Invalid => {
            "open the PR on GitHub to see what it needs."
        }
        MergeRefused::MethodNotAllowed => "check the repository's enabled merge methods on GitHub.",
        MergeRefused::QueueRequired | MergeRefused::QueueRefused => {
            "open the PR on GitHub to see what its merge queue needs."
        }
        MergeRefused::Forbidden => {
            "give AXL_GITHUB_MERGE_TOKEN the Contents repository permission set to write here."
        }
        MergeRefused::Protected => {
            "let the merge token's account merge under the branch's protection rules, or merge \
             it on GitHub."
        }
        MergeRefused::NoMergeToken => "set AXL_GITHUB_MERGE_TOKEN and restart the server.",
        MergeRefused::NoAccess => "check the merge token's repository access.",
        MergeRefused::Gh(_) => "try again shortly.",
    }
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

/// Who asks for a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeCaller {
    /// The human pressed **Merge PR** (`delivery.allow_ui_merge`).
    Ui,
    /// The GitHub poller, its gate passed (`delivery.auto_merge`) for PR `number` of `repo`
    /// (`owner/name`) at `head_sha`: only that PR at that head merges (`MergeError::Moved`
    /// otherwise). `receipts` are the review proofs it relied on, one line each, and
    /// `default_method` the repository's default merge method as GitHub reported it
    /// (`MERGE`, `SQUASH` or `REBASE`).
    Auto {
        repo: String,
        number: i64,
        head_sha: String,
        receipts: Vec<String>,
        default_method: Option<String>,
    },
}

impl MergeCaller {
    fn auto(&self) -> bool {
        matches!(self, Self::Auto { .. })
    }

    /// Whether `pr` (with the merge request `pending` on it, or none) is the PR this caller
    /// may merge: any for the UI; for the poller, the PR and head its gate passed, and a
    /// pending request only when it was submitted for that PR at that head.
    fn allows(&self, pr: &TaskPr, pending: Option<&PendingPrMerge>) -> bool {
        match self {
            Self::Ui => true,
            Self::Auto {
                repo,
                number,
                head_sha,
                ..
            } => {
                let head = match pending {
                    Some(p) if p.pr_url != pr.url => return false,
                    Some(p) => Some(p.head_sha.as_str()),
                    None => pr.head_sha.as_deref(),
                };
                pr.repo.eq_ignore_ascii_case(repo)
                    && pr.number == Some(*number)
                    && head.is_some_and(|h| h.eq_ignore_ascii_case(head_sha))
            }
        }
    }

    /// The receipts' lines for a thread note, empty for the UI.
    fn receipts_text(&self) -> String {
        match self {
            Self::Ui => String::new(),
            Self::Auto { receipts, .. } if receipts.is_empty() => String::new(),
            Self::Auto { receipts, .. } => format!(
                "\n\nReviews relied on:\n{}",
                receipts
                    .iter()
                    .map(|r| format!("- {r}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        }
    }

    /// The event payload's extra fields.
    fn payload(&self, mut p: serde_json::Value) -> serde_json::Value {
        if let (Self::Auto { receipts, .. }, Some(o)) = (self, p.as_object_mut()) {
            o.insert("auto".into(), serde_json::json!("merge"));
            o.insert("receipts".into(), serde_json::json!(receipts));
        }
        p
    }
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

impl DeliveryService {
    /// A pending request is checked for its original PR even if the poller has since moved the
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
        let mut reasons = not_ready(&pr, &findings, effective.blocking_severity());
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
        self.merge_pr(id, merger, MergeCaller::Ui).await
    }

    /// Merges `id`'s PR for `caller`: **Merge PR** on the task page, or the poller's
    /// auto-merge, which skips `delivery.allow_ui_merge` (its own gate already passed). Both
    /// read the PR again, merge only the head Axle judged, pick the method the same way
    /// (`auto_merge::methods` under `delivery.merge_method`, retried on `MethodNotAllowed`)
    /// and use the merge queue when the base requires one.
    pub async fn merge_pr(
        &self,
        id: TaskId,
        merger: Option<&GithubClient>,
        caller: MergeCaller,
    ) -> Result<MergeOutcome, MergeError> {
        let lock = id.as_uuid().as_u128() as usize % self.merge_locks.len();
        let _guard = self.merge_locks[lock].lock().await;
        let task = self.store.get_task(id).await?.ok_or(DeliveryError::from(
            crate::service::tasks::TaskError::NotFound,
        ))?;
        let pending = self.store.pending_pr_merge(id).await?;
        if pending.is_none() && matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(MergeError::Finished);
        }
        let effective = settings::effective(&*self.store, Some(task.project_id)).await?;
        if !caller.auto() && !effective.allow_ui_merge() {
            return Err(MergeError::Off);
        }
        let pr = self
            .mergeable_pr(&task, pending.as_ref())
            .await?
            .ok_or(MergeError::NoPr)?;
        // A merge finished while this waited for the lock selects the stack's next PR: the
        // poller's gate passed for another PR or head, so this one is gated again next poll.
        // The merge request then sends that head as `sha`, so GitHub refuses any other. A
        // pending request is only reconciled, never submitted again, and only for the PR and
        // head it was submitted for.
        if !caller.allows(&pr, pending.as_ref()) {
            return Err(MergeError::Moved);
        }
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
                method,
                AsyncMergeResult::Pending {
                    uuid: pending.uuid,
                    merge_method: Some(method),
                    expected_head_sha: Some(head),
                },
            )
        } else {
            let default = match &caller {
                MergeCaller::Auto { default_method, .. } => default_method.as_deref(),
                MergeCaller::Ui => None,
            };
            let (attempted_head, attempted_method, result) = self
                .submit_merge_request(
                    merger,
                    &repo,
                    &pr,
                    number,
                    effective.blocking_severity(),
                    (effective.merge_method(), default),
                )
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
                (head.clone(), method)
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
                                &task, &pr, merger, &repo, number, &uuid, &head, method, &caller,
                            )
                            .await;
                    }
                    Err(error) => return Err(MergeError::PendingResult(error)),
                };
                (result, Some(uuid))
            }
            result => (result, None),
        };
        match result {
            AsyncMergeResult::Merged { sha } => {
                let merged = Merged {
                    number,
                    method,
                    sha: sha.filter(|s| {
                        !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                    }),
                };
                self.record_ui_merge(&task, &pr, &head, &merged, pending_uuid.as_deref(), &caller)
                    .await?;
                self.refresh_merged(merger, &repo, number).await;
                Ok(MergeOutcome::Merged(merged))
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
                self.record_ui_enqueue(
                    &task,
                    &pr,
                    &head,
                    &queued,
                    pending_uuid.as_deref(),
                    &caller,
                )
                .await?;
                Ok(MergeOutcome::Queued(queued))
            }
            AsyncMergeResult::Pending { uuid, .. } => Ok(MergeOutcome::Pending { number, uuid }),
            AsyncMergeResult::Failed { .. } => {
                let event = TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at: self.clock.now(),
                    actor: Actor::Human,
                    kind: if caller.auto() {
                        TaskEventKind::AutoMergeFailed
                    } else {
                        TaskEventKind::MergeFailedFromUi
                    },
                    note: Some(format!("GitHub could not merge PR #{number}")),
                    payload: Some(
                        caller.payload(serde_json::json!({ "number": number, "head_sha": head })),
                    ),
                };
                self.record_merge_outcome(&task, &event, None, pending_uuid.as_deref())
                    .await?;
                Ok(MergeOutcome::Failed { number })
            }
        }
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
        caller: &MergeCaller,
    ) -> Result<MergeOutcome, MergeError> {
        let live: PullRequest = match merger
            .get_fresh(repo, &format!("/pulls/{number}"))
            .await
            .map_err(MergeError::Read)?
        {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => return Err(MergeError::Read(GhError::Unexpected(304))),
        };
        self.apply_pr(repo, &live, true).await?;

        if live.merged_at.is_some() {
            let merged = Merged {
                number,
                method,
                sha: live.merge_commit_sha.filter(|s| {
                    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                }),
            };
            self.record_ui_merge(task, pr, head, &merged, Some(uuid), caller)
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
                self.record_ui_enqueue(task, pr, head, &queued, Some(uuid), caller)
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
            kind: if caller.auto() {
                TaskEventKind::AutoMergeFailed
            } else {
                TaskEventKind::MergeFailedFromUi
            },
            note: Some(format!("GitHub's merge request for PR #{number} expired")),
            payload: Some(
                caller.payload(serde_json::json!({ "number": number, "head_sha": head })),
            ),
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
        (choice, default): (&str, Option<&str>),
    ) -> Result<(String, MergeMethod, AsyncMergeResult), MergeError> {
        let findings = self.store.review_findings(pr.task_id).await?;
        let why = not_ready(pr, &findings, cutoff);
        if !why.is_empty() {
            return Err(MergeError::NotReady(why));
        }
        let head = pr.head_sha.clone().ok_or(MergeError::Stale)?;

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
            // Record what GitHub says, so the next attempt selects the stack's next open PR:
            // the poller may follow only the stack's current PR, not this one.
            self.apply_pr(repo, &live, true).await?;
            return Err(MergeError::GithubNotReady("it is no longer open".into()));
        }
        if live.head.sha != head {
            return Err(MergeError::Stale);
        }
        if live.draft {
            return Err(MergeError::GithubNotReady("it is a draft".into()));
        }
        match live.mergeable_state.as_deref() {
            Some("clean") => {}
            Some("blocked") if !merger.is_github_enterprise_server() => {}
            Some("blocked") => {
                if merger
                    .has_merge_queue(repo, &live.base.ref_)
                    .await
                    .map_err(MergeError::Read)?
                {
                    let queued = self.enqueue_for_ui(merger, repo, &head, &live).await?;
                    return Ok((head, MergeMethod::Merge, queued));
                }
                return Err(MergeError::GithubNotReady(
                    "branch rules block the merge".into(),
                ));
            }
            other => {
                return Err(MergeError::GithubNotReady(format!(
                    "mergeable state {}",
                    other.unwrap_or("unknown")
                )));
            }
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
        // `delivery.merge_method`: a fixed method alone, or the repository's default, then
        // merge commit, squash and rebase among the methods GitHub permits.
        let candidates = super::auto_merge::methods(&allowed, choice, default);
        for (index, candidate) in candidates.iter().copied().enumerate() {
            match merger.merge_async(repo, number, &head, candidate).await {
                Ok(accepted) => return Ok((head, candidate, accepted)),
                Err(MergeRefused::MethodNotAllowed) if index + 1 < candidates.len() => continue,
                Err(MergeRefused::QueueRequired) => {
                    let queued = self.enqueue_for_ui(merger, repo, &head, &live).await?;
                    return Ok((head, candidate, queued));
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
        caller: &MergeCaller,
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
            kind: if caller.auto() {
                TaskEventKind::AutoQueued
            } else {
                TaskEventKind::QueuedFromUi
            },
            note: Some(if caller.auto() {
                format!(
                    "Auto-merge added PR #{} to the merge queue{place}",
                    q.number
                )
            } else {
                format!(
                    "Added PR #{} to the merge queue from the task page{place}",
                    q.number
                )
            }),
            payload: Some(caller.payload(serde_json::json!({
                "number": q.number,
                "head_sha": head,
                "position": q.position,
                "state": q.state,
            }))),
        };
        let note = if caller.auto() {
            self.system_note(
                task,
                format!("PR #{} added to the merge queue by auto-merge", q.number),
                format!(
                    "Auto-merge: PR #{} ({}) passed Axle's gate at `{}` (delivery.auto_merge); \
                     its base branch requires a merge queue, so Axle added it to the \
                     queue{place}. GitHub merges it once the queue's checks pass.{}",
                    q.number,
                    pr.url,
                    &head[..head.len().min(12)],
                    caller.receipts_text()
                ),
                false,
            )
        } else {
            self.system_note(
                task,
                format!(
                    "PR #{} added to the merge queue from the task page",
                    q.number
                ),
                format!(
                    "The human pressed Merge PR for PR #{} ({}); its base branch requires a \
                     merge queue, so Axle added it to the queue{place}. GitHub merges it once \
                     the queue's checks pass, and Axle records the Merged stage when the \
                     poller reads the merge.",
                    q.number, pr.url,
                ),
                false,
            )
        };
        self.record_merge_outcome(task, &event, Some(&note), pending_uuid)
            .await
    }

    /// Reads the PR just merged and records its snapshot (state, merge commit, Merged stage)
    /// now: the poller may follow only the stack's current PR, and the bottom PR merged here
    /// is not always that one. A failed read leaves it to the poller.
    async fn refresh_merged(&self, merger: &GithubClient, repo: &RepoRef, number: i64) {
        let read = merger.get_fresh(repo, &format!("/pulls/{number}")).await;
        if let Ok(Fetched::Fresh { body, .. }) = read {
            let body: PullRequest = body;
            // The merge happened: a failed write is not the human's error, and the poller
            // records it when it reads the PR.
            let _ = self.apply_pr(repo, &body, true).await;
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
        caller: &MergeCaller,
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
            kind: if caller.auto() {
                TaskEventKind::AutoMerged
            } else {
                TaskEventKind::MergedFromUi
            },
            note: Some(if caller.auto() {
                format!("Auto-merged PR #{} ({how})", m.number)
            } else {
                format!("Merged PR #{} from the task page ({how})", m.number)
            }),
            payload: Some(caller.payload(serde_json::json!({
                "number": m.number,
                "head_sha": head,
                "method": m.method.as_str(),
                "sha": m.sha,
            }))),
        };
        let commit = m
            .sha
            .as_deref()
            .map(|s| format!(", merge commit {}", &s[..s.len().min(12)]))
            .unwrap_or_default();
        let note = if caller.auto() {
            self.system_note(
                task,
                format!("PR #{} auto-merged", m.number),
                format!(
                    "Auto-merged: PR #{} ({}) passed Axle's gate at `{}` (delivery.auto_merge) \
                     and GitHub's branch rules, so Axle merged it with {how}{commit}. Axle \
                     records the Merged stage when the poller reads the merge.{}",
                    m.number,
                    pr.url,
                    &head[..head.len().min(12)],
                    caller.receipts_text()
                ),
                false,
            )
        } else {
            self.system_note(
                task,
                format!("PR #{} merged from the task page", m.number),
                format!(
                    "The human merged PR #{} ({}) from the task page with {how}{commit}. Axle \
                     records the Merged stage when the poller reads the merge.",
                    m.number, pr.url,
                ),
                false,
            )
        };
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
        assert!(not_ready(&pr(), &[], Severity::P2).is_empty());
        let open_p3 = finding(Severity::P3, FindingState::Open);
        let answered_p1 = finding(Severity::P1, FindingState::Answered);
        assert!(not_ready(&pr(), &[open_p3.clone(), answered_p1], Severity::P2).is_empty());
        let open_p1 = finding(Severity::P1, FindingState::Open);
        assert_eq!(
            not_ready(&pr(), &[open_p1.clone(), open_p1], Severity::P2),
            ["2 open review findings at P2 or above."]
        );
        assert_eq!(
            not_ready(&pr(), &[open_p3], Severity::P3),
            ["1 open review finding at P3 or above."]
        );
        let draft = TaskPr {
            mergeable: Some("draft".into()),
            ci_state: CiState::Pending,
            ..pr()
        };
        assert_eq!(
            not_ready(&draft, &[], Severity::P2),
            ["CI is still running.", "The PR is a draft."]
        );
        let unread = TaskPr {
            checked_at: None,
            ..pr()
        };
        assert_eq!(
            not_ready(&unread, &[], Severity::P2),
            ["GitHub has not read the PR yet."]
        );
        let none = TaskPr {
            ci_state: CiState::None,
            mergeable: None,
            ..pr()
        };
        assert_eq!(not_ready(&none, &[], Severity::P2).len(), 2);
    }

    #[test]
    fn blocked_is_ready_only_behind_a_merge_queue() {
        let blocked = TaskPr {
            mergeable: Some("blocked".into()),
            ..pr()
        };
        assert!(not_ready(&blocked, &[], Severity::P2).is_empty());
        let failing = TaskPr {
            ci_state: CiState::Failing,
            ..blocked.clone()
        };
        assert_eq!(
            not_ready(&failing, &[], Severity::P2),
            ["CI is failing.", "Branch rules block the merge."]
        );
        let changes = TaskPr {
            review_state: ReviewState::ChangesRequested,
            ..blocked.clone()
        };
        assert_eq!(
            not_ready(&changes, &[], Severity::P2),
            ["A reviewer requested changes."]
        );
        let open_p1 = finding(Severity::P1, FindingState::Open);
        assert_eq!(
            not_ready(&blocked, &[open_p1], Severity::P2),
            ["1 open review finding at P2 or above."]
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
        assert!(not_ready(&pr(), &[other_number, other_repo], Severity::P2).is_empty());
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
