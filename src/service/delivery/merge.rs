//! **Merge PR** on the task page (`delivery.allow_ui_merge`): when a linked PR is ready, and
//! the merge itself, which reads the PR again first and merges only the head Axle judged.
//!
//! Ready means: open, read by GitHub, CI `passing`, GitHub's `mergeable_state` is `clean`
//! (so not a draft, no conflicts, branch rules met), and no open review finding at or above
//! `review.blocking_severity`. The merge goes out with `sha` set to the head whose CI Axle
//! read, so a push in between is refused by GitHub (409) instead of merging untested code.
//!
//! A base branch that requires a merge queue refuses that merge (`405`). Axle then adds the
//! PR to the queue instead (GraphQL `enqueuePullRequest`, guarded by `expectedHeadOid`), and
//! GitHub merges it once the queue's checks pass. Such a PR may read `blocked` rather than
//! `clean` while ready (the queue is the rule that blocks a direct merge), so `blocked` counts
//! as ready when the base branch has a merge queue and CI and review are otherwise clean.

use time::OffsetDateTime;
use uuid::Uuid;

use super::{DeliveryError, DeliveryService};
use crate::delivery::github::api::{PullRequest, Repository};
use crate::delivery::github::client::{Fetched, GhError, GithubClient, MergeMethod, MergeRefused};
use crate::delivery::links::RepoRef;
use crate::domain::{
    Actor, CiState, FindingState, PrState, ReviewFinding, ReviewState, Severity, Task, TaskEvent,
    TaskEventKind, TaskId, TaskPr, TaskStatus,
};
use crate::service::settings;

/// Why a PR is not ready to merge from the UI, one sentence each (empty: ready). `findings`
/// may span every PR the task holds; only those left on `pr` count. `queue`: the PR's base
/// branch has a merge queue, so `blocked` is ready when CI passes and no review asks for
/// changes (the queue itself is what blocks a direct merge).
pub fn not_ready(
    pr: &TaskPr,
    findings: &[ReviewFinding],
    cutoff: Severity,
    queue: bool,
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
        Some("blocked")
            if queue
                && pr.ci_state == CiState::Passing
                && pr.review_state != ReviewState::ChangesRequested => {}
        Some("blocked") => why.push("Branch rules block the merge.".to_string()),
        Some("behind") => why.push("The PR is behind its base branch.".to_string()),
        Some("unstable") => why.push("Some checks are not passing.".to_string()),
        _ => why.push("GitHub has not said whether the PR can merge yet.".to_string()),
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
    /// The base branch has a merge queue: pressing adds the PR to it.
    pub queue: bool,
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
    #[error(
        "GitHub refused every merge method Axle tried ({0}) as not allowed in this repository; \
         nothing was merged. Merge it on GitHub, or check the repository's merge settings."
    )]
    AllMethodsRefused(String),
    #[error("{0}. Nothing was merged; {hint}", hint = refusal_hint(.0))]
    Refused(MergeRefused),
    #[error("Could not read the PR from GitHub ({0}); nothing was merged. Try again shortly.")]
    Read(GhError),
    #[error(transparent)]
    Delivery(#[from] DeliveryError),
}

fn refusal_hint(r: &MergeRefused) -> &'static str {
    match r {
        MergeRefused::HeadMoved => "wait for the poller to read the new head, then try again.",
        MergeRefused::NotMergeable
        | MergeRefused::Invalid
        | MergeRefused::MethodNotAllowed
        | MergeRefused::QueueRequired => "open the PR on GitHub to see what it needs.",
        MergeRefused::QueueRefused => "open the PR on GitHub to see what its merge queue needs.",
        MergeRefused::Forbidden => {
            "give AXL_GITHUB_MERGE_TOKEN write access to contents and pull requests here."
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

/// What **Merge PR** did.
#[derive(Debug, Clone)]
pub enum MergeOutcome {
    Merged(Merged),
    /// Added to the merge queue; GitHub merges it later.
    Queued(Queued),
}

impl DeliveryService {
    /// The task's first open GitHub PR in stack order (the bottom of the stack merges
    /// first), when the task is open.
    async fn mergeable_pr(&self, task: &Task) -> Result<Option<TaskPr>, MergeError> {
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Ok(None);
        }
        Ok(self
            .store
            .task_prs(&[task.id])
            .await?
            .into_iter()
            .find(|p| p.number.is_some() && p.state == PrState::Open))
    }

    /// Whether `pr`'s base branch has a merge queue, asked only when GitHub last read the PR
    /// as `blocked` (a ready PR otherwise reads `clean`). A failed lookup counts as no queue,
    /// which leaves a `blocked` PR not ready.
    async fn blocked_by_queue(&self, merger: &GithubClient, repo: &RepoRef, pr: &TaskPr) -> bool {
        if pr.mergeable.as_deref() != Some("blocked") {
            return false;
        }
        let Some(base) = pr.base_ref.as_deref() else {
            return false;
        };
        merger.has_merge_queue(repo, base).await.unwrap_or(false)
    }

    /// Whether the task page shows **Merge PR** for `task`: the project allows it, a merge
    /// credential exists (`merger`), and the task is open with an open GitHub PR. `None`
    /// hides it; otherwise the offer says why it is disabled, if it is.
    pub async fn merge_offer(
        &self,
        task: &Task,
        merger: Option<&GithubClient>,
    ) -> Result<Option<MergeOffer>, MergeError> {
        let effective = settings::effective(&*self.store, Some(task.project_id)).await?;
        if !effective.allow_ui_merge() {
            return Ok(None);
        }
        let Some(pr) = self.mergeable_pr(task).await? else {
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
        let findings = self.store.review_findings(task.id).await?;
        let queue = self.blocked_by_queue(merger, &repo, &pr).await;
        Ok(Some(MergeOffer {
            not_ready: not_ready(&pr, &findings, effective.blocking_severity(), queue),
            queue,
        }))
    }

    /// Merges `id`'s PR from the task page. Every condition is checked again now: the
    /// setting, the stored readiness, then GitHub's own view of the PR (still open, not a
    /// draft, `clean`, and its head the commit whose CI Axle read). The merge uses the first
    /// method the repository allows (merge commit, squash, rebase) and `sha` guards the head.
    /// On success the history records `merged_from_ui`, the thread gets a note, and the
    /// poller is left to record the Merged stage as it does for any merge.
    ///
    /// When the base branch requires a merge queue (GitHub reads the PR `blocked` and the
    /// branch has a queue, or refuses the merge with `405` naming the queue, or with any
    /// `405` when the branch has one), the PR is added to the queue instead, guarded by the
    /// same head: the history records `queued_from_ui` and GitHub merges it later.
    pub async fn merge_from_ui(
        &self,
        id: TaskId,
        merger: Option<&GithubClient>,
    ) -> Result<MergeOutcome, MergeError> {
        let task = self.store.get_task(id).await?.ok_or(DeliveryError::from(
            crate::service::tasks::TaskError::NotFound,
        ))?;
        if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
            return Err(MergeError::Finished);
        }
        let effective = settings::effective(&*self.store, Some(task.project_id)).await?;
        if !effective.allow_ui_merge() {
            return Err(MergeError::Off);
        }
        let pr = self.mergeable_pr(&task).await?.ok_or(MergeError::NoPr)?;
        let (Some(number), Some(repo)) = (pr.number, RepoRef::parse(&pr.repo)) else {
            return Err(MergeError::NoPr);
        };
        let merger = merger.ok_or(MergeError::NoCredential)?;
        if !merger.can_merge(&repo).await {
            return Err(MergeError::NoCredential);
        }
        let findings = self.store.review_findings(task.id).await?;
        let queue = self.blocked_by_queue(merger, &repo, &pr).await;
        let why = not_ready(&pr, &findings, effective.blocking_severity(), queue);
        if !why.is_empty() {
            return Err(MergeError::NotReady(why));
        }
        let head = pr.head_sha.clone().ok_or(MergeError::Stale)?;

        // GitHub's view now, not the last poll's.
        let live: PullRequest = match merger
            .get_fresh(&repo, &format!("/pulls/{number}"))
            .await
            .map_err(MergeError::Read)?
        {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => return Err(MergeError::Read(GhError::Unexpected(304))),
        };
        if live.state != "open" || live.merged_at.is_some() {
            // Record what GitHub says, so the next attempt selects the stack's next open PR:
            // the poller may follow only the stack's current PR, not this one.
            self.apply_pr(&repo, &live, true).await?;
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
            Some("blocked")
                if merger
                    .has_merge_queue(&repo, &live.base.ref_)
                    .await
                    .unwrap_or(false) =>
            {
                // A direct merge would be refused (405): straight to the queue.
                return self
                    .enqueue_from_ui(merger, &repo, &task, &pr, &head, &live)
                    .await;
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
            .get_fresh_for_merge(&repo, "")
            .await
            .map_err(MergeError::Read)?
        {
            Fetched::Fresh { body, .. } => body,
            Fetched::NotModified => return Err(MergeError::Read(GhError::Unexpected(304))),
        };
        // Methods GitHub says are on, or did not say: tried in order, going on to the next
        // only when GitHub answers that this method is not allowed.
        let candidates = MergeMethod::candidates(&allowed);
        if candidates.is_empty() {
            return Err(MergeError::NoMethod);
        }
        let mut tried = Vec::new();
        let mut outcome = None;
        for method in candidates {
            match merger.merge(&repo, number, &head, method).await {
                Ok(result) => {
                    outcome = Some((method, result));
                    break;
                }
                Err(MergeRefused::MethodNotAllowed) => tried.push(method.as_str()),
                Err(MergeRefused::QueueRequired) => {
                    return self
                        .enqueue_from_ui(merger, &repo, &task, &pr, &head, &live)
                        .await;
                }
                // GitHub's wording for a queue-required refusal is not documented: any 405
                // on a branch with a merge queue goes to the queue too.
                Err(MergeRefused::NotMergeable)
                    if merger
                        .has_merge_queue(&repo, &live.base.ref_)
                        .await
                        .unwrap_or(false) =>
                {
                    return self
                        .enqueue_from_ui(merger, &repo, &task, &pr, &head, &live)
                        .await;
                }
                Err(other) => return Err(MergeError::Refused(other)),
            }
        }
        let Some((method, result)) = outcome else {
            return Err(MergeError::AllMethodsRefused(tried.join(", ")));
        };
        if !result.merged {
            return Err(MergeError::Refused(MergeRefused::NotMergeable));
        }
        let merged = Merged {
            number,
            method,
            sha: result.sha.filter(|s| {
                !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
            }),
        };
        self.record_ui_merge(&task, &pr, &head, &merged).await?;
        self.refresh_merged(merger, &repo, number).await;
        Ok(MergeOutcome::Merged(merged))
    }

    /// Adds the PR to its base branch's merge queue while its head is still `head`. When
    /// GitHub refuses without saying why, the PR is read again: a moved head is said as such.
    async fn enqueue_from_ui(
        &self,
        merger: &GithubClient,
        repo: &RepoRef,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        live: &PullRequest,
    ) -> Result<MergeOutcome, MergeError> {
        let node_id = live
            .node_id
            .as_deref()
            .filter(|n| !n.is_empty())
            .ok_or(MergeError::Refused(MergeRefused::QueueRefused))?;
        let entry = match merger.enqueue(repo, node_id, head).await {
            Ok(entry) => entry,
            Err(MergeRefused::QueueRefused) => {
                let moved = match merger
                    .get_fresh::<PullRequest>(repo, &format!("/pulls/{}", live.number))
                    .await
                {
                    Ok(Fetched::Fresh { body, .. }) => body.head.sha != head,
                    _ => false,
                };
                return Err(MergeError::Refused(if moved {
                    MergeRefused::HeadMoved
                } else {
                    MergeRefused::QueueRefused
                }));
            }
            Err(other) => return Err(MergeError::Refused(other)),
        };
        let queued = Queued {
            number: live.number,
            position: entry.position.filter(|p| *p > 0),
            state: entry.state.filter(|s| {
                !s.is_empty()
                    && s.len() <= 32
                    && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
            }),
        };
        self.record_ui_enqueue(task, pr, head, &queued).await?;
        Ok(MergeOutcome::Queued(queued))
    }

    /// The history event and the thread note of an enqueue from the UI.
    async fn record_ui_enqueue(
        &self,
        task: &Task,
        pr: &TaskPr,
        head: &str,
        q: &Queued,
    ) -> Result<(), MergeError> {
        let now: OffsetDateTime = self.clock.now();
        let place = q
            .position
            .map(|p| format!(" at position {p}"))
            .unwrap_or_default();
        self.store
            .append_task_event(&TaskEvent {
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
            })
            .await?;
        let note = self.system_note(
            task,
            format!(
                "PR #{} added to the merge queue from the task page",
                q.number
            ),
            format!(
                "The human pressed Merge PR for PR #{} ({}); its base branch requires a merge \
                 queue, so Axle added it to the queue{place}. GitHub merges it once the \
                 queue's checks pass, and Axle records the Merged stage when the poller reads \
                 the merge.",
                q.number, pr.url,
            ),
            false,
        );
        self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        self.notifier()
            .changed(task, TaskEventKind::QueuedFromUi)
            .await;
        Ok(())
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
    ) -> Result<(), MergeError> {
        let now: OffsetDateTime = self.clock.now();
        let how = match m.method {
            MergeMethod::Merge => "a merge commit",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
        };
        self.store
            .append_task_event(&TaskEvent {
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
            })
            .await?;
        let note = self.system_note(
            task,
            format!("PR #{} merged from the task page", m.number),
            format!(
                "The human merged PR #{} ({}) from the task page with {how}{}. Axle records \
                 the Merged stage when the poller reads the merge.",
                m.number,
                pr.url,
                m.sha
                    .as_deref()
                    .map(|s| format!(", merge commit {}", &s[..s.len().min(12)]))
                    .unwrap_or_default()
            ),
            false,
        );
        self.store.insert_message(&note, None).await?;
        self.notifier().message_created(&note).await;
        self.notifier()
            .changed(task, TaskEventKind::MergedFromUi)
            .await;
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
            linked_at: datetime!(2026-11-28 09:00 UTC),
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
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
        assert!(not_ready(&pr(), &[], Severity::P2, false).is_empty());
        let open_p3 = finding(Severity::P3, FindingState::Open);
        let answered_p1 = finding(Severity::P1, FindingState::Answered);
        assert!(not_ready(&pr(), &[open_p3.clone(), answered_p1], Severity::P2, false).is_empty());
        let open_p1 = finding(Severity::P1, FindingState::Open);
        assert_eq!(
            not_ready(&pr(), &[open_p1.clone(), open_p1], Severity::P2, false),
            ["2 open review findings at P2 or above."]
        );
        assert_eq!(
            not_ready(&pr(), &[open_p3], Severity::P3, false),
            ["1 open review finding at P3 or above."]
        );
        let draft = TaskPr {
            mergeable: Some("draft".into()),
            ci_state: CiState::Pending,
            ..pr()
        };
        assert_eq!(
            not_ready(&draft, &[], Severity::P2, false),
            ["CI is still running.", "The PR is a draft."]
        );
        let unread = TaskPr {
            checked_at: None,
            ..pr()
        };
        assert_eq!(
            not_ready(&unread, &[], Severity::P2, false),
            ["GitHub has not read the PR yet."]
        );
        let none = TaskPr {
            ci_state: CiState::None,
            mergeable: None,
            ..pr()
        };
        assert_eq!(not_ready(&none, &[], Severity::P2, false).len(), 2);
    }

    #[test]
    fn blocked_is_ready_only_behind_a_merge_queue() {
        let blocked = TaskPr {
            mergeable: Some("blocked".into()),
            ..pr()
        };
        assert_eq!(
            not_ready(&blocked, &[], Severity::P2, false),
            ["Branch rules block the merge."]
        );
        assert!(not_ready(&blocked, &[], Severity::P2, true).is_empty());
        let failing = TaskPr {
            ci_state: CiState::Failing,
            ..blocked.clone()
        };
        assert_eq!(
            not_ready(&failing, &[], Severity::P2, true),
            ["CI is failing.", "Branch rules block the merge."]
        );
        let changes = TaskPr {
            review_state: ReviewState::ChangesRequested,
            ..blocked.clone()
        };
        assert_eq!(
            not_ready(&changes, &[], Severity::P2, true),
            ["Branch rules block the merge."]
        );
        let open_p1 = finding(Severity::P1, FindingState::Open);
        assert_eq!(
            not_ready(&blocked, &[open_p1], Severity::P2, true),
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
        assert!(not_ready(&pr(), &[other_number, other_repo], Severity::P2, false).is_empty());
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
