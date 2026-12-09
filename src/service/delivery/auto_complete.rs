//! `delivery.auto_complete`: the GitHub poller finishes a task its agent left `claimed`.
//!
//! A task can hold several PRs (a stack); the rules look at all of them (`stack_verdict`).
//!
//! - **Clean stack.** A `claimed` task whose every open PR's head has green CI, a review,
//!   and no unresolved review threads (the others merged, or closed and ignored) is
//!   completed (`complete_task`, as `task_complete` does). An open PR whose review state was
//!   not read this cycle keeps it pending.
//! - **Merged stack.** A `claimed` or `blocked` task whose last open PR was merged into the
//!   default branch (every other PR merged or closed) is completed whatever its review said:
//!   the merge is the owner's decision.
//! - **Reverse.** A `delivering` task before Merged whose open PR (any of them) gets a review
//!   thread after the completion that is unresolved and not outdated goes back to `claimed`
//!   for its owner, who is woken as for any review. A merge never reopens anything.
//!
//! Every move is a guarded store write (status, owner session, `version`), so the same
//! state polled twice writes once. The verdicts themselves (`verdict`, `stack_verdict`) are
//! pure.

use time::OffsetDateTime;
use uuid::Uuid;

use super::auto_merge::MergeView;
use super::{DeliveryError, DeliveryService};
use crate::delivery::github::api::{GqlPull, parse_time};
use crate::delivery::github::findings::{is_codex, is_review_request};
use crate::delivery::github::review_sources::{self, ReviewPolicy, ReviewProof};
use crate::domain::{
    Actor, CiState, DeliveryStage, PrState, Task, TaskEvent, TaskEventKind, TaskPr, TaskStatus,
    WakeTrigger,
};
use crate::service::settings;
use crate::service::tasks::TaskError;
use crate::store::{CompleteRequest, LeaseUpdate, TransitionRequest, completes_into_delivering};

/// What one GraphQL read says of a PR's review state, reduced to what the rules need.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    pub head_sha: String,
    pub open: bool,
    pub draft: bool,
    /// GitHub says the PR conflicts with its base (`UNKNOWN` is not a conflict).
    pub conflicting: bool,
    /// `!proofs.is_empty()`: a qualifying reviewer's review or Codex receipt is on the head
    /// (`review_sources`; a carried-over review is the caller's, see `reviewed_on_head`).
    pub reviewed_on_head: bool,
    /// The proofs on the head (`review_sources::proofs`).
    pub proofs: Vec<ReviewProof>,
    /// The proofs on other heads, which may carry over (`review_sources::effective`).
    pub prior_proofs: Vec<ReviewProof>,
    /// GitHub's own view of whether the PR can merge, for `delivery.auto_merge`.
    pub github: MergeView,
    /// Codex's review rounds as this read shows them, oldest first.
    pub codex_rounds: Vec<CodexRound>,
    /// Someone (not a bot) asked for a review after Codex's last round: Codex has not
    /// answered yet.
    pub request_pending: bool,
    /// Axle's "review cap reached" comment is in the conversation.
    pub cap_marker: bool,
    /// A reviewer's latest decision is `CHANGES_REQUESTED`.
    pub changes_requested: bool,
    /// Every thread was read (no further page).
    pub threads_complete: bool,
    pub threads: Vec<ThreadSeen>,
}

/// One commit Codex reviewed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexRound {
    /// Lowercase; a receipt may give a prefix.
    pub sha: String,
    /// No findings: a receipt, or a summary with no Codex review comments on the commit.
    pub clean: bool,
    /// When it was posted (the latest, for a commit with several); `None` when GitHub did
    /// not say.
    pub at: Option<OffsetDateTime>,
}

/// One review thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSeen {
    pub resolved: bool,
    pub outdated: bool,
    /// When its first comment was written; `None` when GitHub did not say.
    pub opened_at: Option<OffsetDateTime>,
}

impl Verdict {
    /// Clean on its head: open, not a draft, not conflicting with its base, reviewed there, no change request, every thread
    /// read and resolved (outdated ones too). CI is the caller's (the stored word).
    pub fn clean(&self) -> bool {
        self.open
            && !self.draft
            && !self.conflicting
            && self.reviewed_on_head
            && !self.changes_requested
            && self.threads_complete
            && self.threads.iter().all(|t| t.resolved)
    }

    /// Codex's last round, if any.
    pub fn last_round(&self) -> Option<&CodexRound> {
        self.codex_rounds.last()
    }

    /// Whether Codex reviewed `sha` (a prefix on either side matches).
    pub fn codex_reviewed(&self, sha: &str) -> bool {
        let sha = sha.to_ascii_lowercase();
        self.codex_rounds
            .iter()
            .any(|r| r.sha.starts_with(&sha) || sha.starts_with(r.sha.as_str()))
    }

    /// Every thread was read and each is resolved or no longer on the diff.
    pub fn threads_settled(&self) -> bool {
        self.threads_complete && self.threads.iter().all(|t| t.resolved || t.outdated)
    }

    /// The unresolved threads still on the diff that were opened after `since`.
    pub fn new_findings(&self, since: OffsetDateTime) -> usize {
        self.threads
            .iter()
            .filter(|t| !t.resolved && !t.outdated && t.opened_at.is_some_and(|at| at > since))
            .count()
    }
}

/// The verdict of `p` under the default review policy (no allow-list, no agent accounts).
pub fn verdict(p: &GqlPull) -> Verdict {
    verdict_with(p, &ReviewPolicy::default())
}

/// The verdict of `p`: who may prove a review round is `policy`'s (`review_sources`).
pub fn verdict_with(p: &GqlPull, policy: &ReviewPolicy) -> Verdict {
    use std::collections::HashMap;
    let head = p.head_ref_oid.to_ascii_lowercase();
    let (proofs, prior_proofs): (Vec<ReviewProof>, Vec<ReviewProof>) =
        review_sources::proofs(p, policy)
            .into_iter()
            .partition(|r| r.on(&head));
    let rounds = codex_rounds(p);
    let last_at = rounds.iter().filter_map(|r| r.at).max();
    let is_bot = |c: &crate::delivery::github::api::GqlComment| {
        c.author
            .as_ref()
            .is_some_and(|a| a.typename.as_deref() == Some("Bot"))
    };
    let request_pending = p
        .comments
        .nodes
        .iter()
        .rev()
        .find(|c| !is_bot(c) && is_review_request(&c.body))
        .is_some_and(|c| match (parse_time(c.created_at.as_deref()), last_at) {
            (_, None) => rounds.is_empty(),
            (Some(asked), Some(last)) => asked > last,
            (None, Some(_)) => false,
        });
    let cap_marker = p
        .comments
        .nodes
        .iter()
        .any(|c| c.body.contains(super::review_rounds::CAP_MARKER));
    let mut latest: HashMap<&str, &str> = HashMap::new();
    for r in &p.reviews.nodes {
        if let Some(who) = r.author.as_ref().map(|a| a.login.as_str())
            && matches!(
                r.state.as_str(),
                "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
            )
        {
            latest.insert(who, r.state.as_str());
        }
    }
    let threads: Vec<ThreadSeen> = p
        .review_threads
        .nodes
        .iter()
        .map(|t| ThreadSeen {
            resolved: t.is_resolved,
            outdated: t.is_outdated,
            opened_at: t
                .comments
                .nodes
                .first()
                .and_then(|c| parse_time(c.created_at.as_deref())),
        })
        .collect();
    let github = MergeView {
        merge_state: p.merge_state_status.clone(),
        review_decision: p.review_decision.clone(),
        title: p.title.clone(),
        paths: p
            .files
            .as_ref()
            .filter(|f| f.nodes.len() as i64 >= f.total_count)
            .map(|f| f.nodes.iter().map(|n| n.path.clone()).collect()),
        lines: p.additions.zip(p.deletions).map(|(a, d)| a + d),
        merge_queue: p.is_merge_queue_enabled,
        repo: p.repo.clone(),
        base_sha: p.base_ref_oid.clone(),
        node_id: p.id.clone(),
        native_enabled: p.auto_merge_request.as_ref().is_some_and(|v| !v.is_null()),
        gate_required: p
            .base_ref
            .as_ref()
            .and_then(|b| b.branch_protection_rule.as_ref())
            .and_then(|r| r.required_status_check_contexts.as_ref())
            .filter(|c| {
                c.iter()
                    .any(|c| c == crate::delivery::github::api::GATE_CONTEXT)
            })
            .map(|_| true),
    };
    Verdict {
        head_sha: head,
        open: p.state == "OPEN",
        draft: p.is_draft,
        conflicting: p.mergeable.as_deref() == Some("CONFLICTING"),
        reviewed_on_head: !proofs.is_empty(),
        proofs,
        prior_proofs,
        github,
        codex_rounds: rounds,
        request_pending,
        cap_marker,
        changes_requested: latest.values().any(|s| *s == "CHANGES_REQUESTED"),
        threads_complete: !p.review_threads.page_info.has_next_page
            && threads.len() as i64 >= p.review_threads.total_count,
        threads,
    }
}

/// Codex's rounds on `p`, oldest first: each commit one of its reviews was left on (clean
/// when the review holds no comments), and each commit a bot's receipt names (clean) or its
/// summary names (clean when it says `has_any_findings: false`, or, when it does not say,
/// unless a Codex review with comments is on that commit). A commit
/// seen more than once is one round, clean only if every sighting is.
pub fn codex_rounds(p: &GqlPull) -> Vec<CodexRound> {
    let mut seen: Vec<CodexRound> = Vec::new();
    let mut add = |sha: String, clean: bool, at: Option<OffsetDateTime>| match seen
        .iter_mut()
        .find(|r| r.sha.starts_with(&sha) || sha.starts_with(r.sha.as_str()))
    {
        Some(r) => {
            r.clean &= clean;
            r.at = r.at.max(at);
            if sha.len() > r.sha.len() {
                r.sha = sha;
            }
        }
        None => seen.push(CodexRound { sha, clean, at }),
    };
    let findings_on = |sha: &str| {
        p.reviews.nodes.iter().any(|r| {
            r.author.as_ref().is_some_and(|a| is_codex(&a.login))
                && r.comments.as_ref().is_none_or(|c| c.total_count > 0)
                && r.commit.as_ref().is_some_and(|c| {
                    let oid = c.oid.to_ascii_lowercase();
                    oid.starts_with(sha) || sha.starts_with(oid.as_str())
                })
        })
    };
    for r in &p.reviews.nodes {
        if r.state == "PENDING" || !r.author.as_ref().is_some_and(|a| is_codex(&a.login)) {
            continue;
        }
        if let Some(c) = &r.commit {
            let clean = r.comments.as_ref().is_some_and(|c| c.total_count == 0);
            add(
                c.oid.to_ascii_lowercase(),
                clean,
                parse_time(r.submitted_at.as_deref()),
            );
        }
    }
    for c in &p.comments.nodes {
        if !c
            .author
            .as_ref()
            .is_some_and(|a| a.typename.as_deref() == Some("Bot"))
        {
            continue;
        }
        for r in receipts(&c.body) {
            let clean = !r.summary || r.findings.map_or_else(|| !findings_on(&r.sha), |f| !f);
            add(r.sha, clean, parse_time(c.created_at.as_deref()));
        }
    }
    seen.sort_by_key(|r| r.at);
    seen
}

/// A commit a review bot's conversation comment says it reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Lowercase; may be a prefix (7 characters or more).
    pub sha: String,
    /// From the summary's machine-readable state, which Codex writes for every completed
    /// round, findings or not; a plain receipt is written for a clean round only.
    pub summary: bool,
    /// The summary's `has_any_findings`, when it says.
    pub findings: Option<bool>,
}

/// The commits a review bot's conversation comment says it reviewed: Codex's receipt
/// (`Reviewed commit: `<sha or prefix>``) and its summary's machine-readable state
/// (`codex-review-state:v1 {"code_review": {"commit_sha": …, "status": "completed"}}`). A
/// prefix shorter than 7 characters, or anything not hex, is ignored.
pub fn receipts(body: &str) -> Vec<Receipt> {
    let sha = |s: &str| {
        let s = s.trim().to_ascii_lowercase();
        (s.len() >= 7 && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then_some(s)
    };
    let mut out = Vec::new();
    for (i, _) in body.match_indices("Reviewed commit:") {
        let rest = &body[i + "Reviewed commit:".len()..];
        if let Some(open) = rest.find('`')
            && rest[..open]
                .trim_matches(|c: char| c.is_whitespace() || c == '*')
                .is_empty()
            && let Some(len) = rest[open + 1..].find('`')
            && let Some(s) = sha(&rest[open + 1..open + 1 + len])
        {
            out.push(Receipt {
                sha: s,
                summary: false,
                findings: None,
            });
        }
    }
    if let Some(i) = body.find("codex-review-state:v1") {
        let rest = &body[i..];
        if let (Some(start), Some(end)) = (rest.find('{'), rest.find("-->"))
            && start < end
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(rest[start..end].trim())
        {
            let review = &v["code_review"];
            if review["status"] == "completed"
                && let Some(s) = review["commit_sha"].as_str().and_then(sha)
            {
                out.push(Receipt {
                    sha: s,
                    summary: true,
                    findings: review["has_any_findings"].as_bool(),
                });
            }
        }
    }
    out
}

/// The commits of `receipts(body)`.
pub fn receipt_commits(body: &str) -> Vec<String> {
    receipts(body).into_iter().map(|r| r.sha).collect()
}

/// Where a task's stack of PRs stands (see `stack_verdict`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackVerdict {
    /// Every open PR is clean on its head with CI passing (the others merged or closed).
    Clean,
    /// Every PR that was not closed unmerged is merged, and there is at least one.
    Merged,
    /// Anything else, with the first PR that holds it (its number), when one does.
    Pending(Option<i64>),
}

/// The proofs that count for `v`'s head on `pr`: those on it, and those on an earlier head
/// with the identical diff (`review_sources::effective`).
pub fn head_proofs(pr: &TaskPr, v: &Verdict) -> Vec<ReviewProof> {
    let mut all = v.proofs.clone();
    all.extend(v.prior_proofs.iter().cloned());
    review_sources::effective(&all, &v.head_sha, &pr.review_marks)
}

/// Whether `pr`'s head counts as reviewed by `v` (read on that head): a qualifying review or
/// a clean round's receipt on it, or one on an earlier head with the same diff
/// (`head_proofs`), and no review request on it still unanswered (one Axle posted, or
/// anyone's after Codex's last round).
pub fn reviewed_on_head(pr: &TaskPr, v: &Verdict) -> bool {
    let head = v.head_sha.as_str();
    let marks = &pr.review_marks;
    let same = |h: &Option<String>| h.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(head));
    let pending = (same(&marks.requested_head) && !v.codex_reviewed(head)) || v.request_pending;
    !pending && (v.reviewed_on_head || !head_proofs(pr, v).is_empty())
}

/// Whether the open PR `pr` is clean by `v`: read on the head whose CI Axle read, CI
/// passing, not seen conflicting by the last single read, reviewed on that head
/// (`reviewed_on_head`), not stopped at the review cap, and clean by its review state.
fn pr_clean(pr: &TaskPr, v: Option<&Verdict>) -> bool {
    let Some(v) = v else {
        return false;
    };
    let on_head = pr
        .head_sha
        .as_deref()
        .is_some_and(|h| v.head_sha.eq_ignore_ascii_case(h));
    on_head
        && v.open
        && pr.ci_state == CiState::Passing
        && pr.mergeable.as_deref() != Some("dirty")
        && !pr.review_marks.cap_reached
        && !pr.review_marks.cap_noted
        && Verdict {
            reviewed_on_head: reviewed_on_head(pr, v),
            ..v.clone()
        }
        .clean()
}

/// The task-level rule over each linked PR (in stack order) and its review state as read
/// this cycle (`None`: not read). Closed, unmerged PRs (superseded) are ignored; an open PR
/// not read is never clean; a task whose PRs are all closed is pending.
pub fn stack_verdict(prs: &[(TaskPr, Option<Verdict>)]) -> StackVerdict {
    let live: Vec<&(TaskPr, Option<Verdict>)> = prs
        .iter()
        .filter(|(p, _)| p.state != PrState::Closed)
        .collect();
    if live.is_empty() {
        return StackVerdict::Pending(None);
    }
    if live.iter().all(|(p, _)| p.state == PrState::Merged) {
        return StackVerdict::Merged;
    }
    match live
        .iter()
        .find(|(p, v)| p.state == PrState::Open && !pr_clean(p, v.as_ref()))
    {
        Some((p, _)) => StackVerdict::Pending(p.number),
        None => StackVerdict::Clean,
    }
}

/// " (k of N)" naming `pr`'s place in its task's stack, or nothing for a task with one PR.
pub fn place(pr: &TaskPr) -> String {
    if pr.of > 1 {
        format!(" ({} of {})", pr.position, pr.of)
    } else {
        String::new()
    }
}

/// How often a merge's completion is tried again after its guard lost a race.
const MERGE_RETRIES: usize = 3;

/// What `apply_pr_verdict` did.
#[derive(Debug, Clone)]
pub enum AutoOutcome {
    /// The task was completed (as it is now).
    Completed(Task),
    /// The task went back to `claimed`.
    Reopened(Task),
    /// The verdict called for a move, but its guarded write lost a race (the task changed
    /// since it was read): nothing was written, and the same verdict should be tried again.
    Missed,
    Nothing,
}

impl DeliveryService {
    /// Whether `delivery.auto_complete` is on for `task`'s project.
    pub async fn auto_complete_on(&self, task: &Task) -> Result<bool, DeliveryError> {
        Ok(settings::effective(&*self.store, Some(task.project_id))
            .await
            .map_err(DeliveryError::Store)?
            .auto_complete())
    }

    /// Applies the review state of `task`'s PRs as read this cycle (`reads`: every linked
    /// PR as stored, in stack order, each with its GraphQL read or `None`): completes a
    /// `claimed` task whose stack is clean, or reopens a `delivering` one with new findings
    /// on any open PR (see the module comment). Anything else, or the setting off, does
    /// nothing.
    pub async fn apply_stack_verdict(
        &self,
        task: &Task,
        reads: &[(TaskPr, Option<Verdict>)],
    ) -> Result<AutoOutcome, DeliveryError> {
        if !self.auto_complete_on(task).await? {
            return Ok(AutoOutcome::Nothing);
        }
        match task.status {
            TaskStatus::Claimed if stack_verdict(reads) == StackVerdict::Clean => {
                self.complete_clean(task, reads).await
            }
            TaskStatus::Delivering => {
                for (pr, v) in reads {
                    let (Some(number), Some(head), Some(v)) =
                        (pr.number, pr.head_sha.as_deref(), v.as_ref())
                    else {
                        continue;
                    };
                    // Only the head whose CI Axle read counts.
                    if pr.state != PrState::Open
                        || !v.open
                        || !v.head_sha.eq_ignore_ascii_case(head)
                    {
                        continue;
                    }
                    match self.reopen_on_findings(task, pr, number, v).await? {
                        AutoOutcome::Nothing => {}
                        done => return Ok(done),
                    }
                }
                Ok(AutoOutcome::Nothing)
            }
            _ => Ok(AutoOutcome::Nothing),
        }
    }

    /// Completes `task`, whose stack is clean (`reads`, see `apply_stack_verdict`).
    async fn complete_clean(
        &self,
        task: &Task,
        reads: &[(TaskPr, Option<Verdict>)],
    ) -> Result<AutoOutcome, DeliveryError> {
        let open: Vec<&TaskPr> = reads
            .iter()
            .map(|(p, _)| p)
            .filter(|p| p.state == PrState::Open)
            .collect();
        let Some(top) = open.last() else {
            return Ok(AutoOutcome::Nothing);
        };
        let (Some(number), Some(head)) = (top.number, top.head_sha.as_deref()) else {
            return Ok(AutoOutcome::Nothing);
        };
        let short = &head[..head.len().min(7)];
        let links: Vec<String> = reads
            .iter()
            .filter(|(p, _)| p.state != PrState::Closed)
            .map(|(p, _)| p.url.clone())
            .collect();
        let (body, summary) = if let [pr] = open.as_slice() {
            (
                format!(
                    "Auto-completed: review clean, CI green. PR #{number}{} ({}) at `{short}` \
                     has passing CI, a review, and no unresolved review threads. Delivery \
                     tracking (merge, release) carries on from here.",
                    place(pr),
                    pr.url
                ),
                format!(
                    "Auto-completed by Axle: PR #{number}{} is clean at {short} (CI green, \
                     reviewed, no unresolved review threads). {}",
                    place(pr),
                    pr.url
                ),
            )
        } else {
            let names = open
                .iter()
                .map(|p| format!("#{}{}", p.number.unwrap_or_default(), place(p)))
                .collect::<Vec<_>>()
                .join(", ");
            (
                format!(
                    "Auto-completed: review clean, CI green. Every open PR of this task ({names}) \
                     has passing CI, a review on its head, and no unresolved review threads. \
                     Delivery tracking (merge, release) carries on from here.\n\n{}",
                    links.join("\n")
                ),
                format!(
                    "Auto-completed by Axle: PRs {names} are clean (CI green, reviewed, no \
                     unresolved review threads). {}",
                    links.join(" ")
                ),
            )
        };
        let numbers: Vec<i64> = open.iter().filter_map(|p| p.number).collect();
        let done = self
            .system_complete(
                task,
                &[TaskStatus::Claimed],
                "Auto-completed: review clean, CI green".into(),
                body,
                summary,
                serde_json::json!({ "auto": "clean_pr", "head_sha": head, "prs": numbers }),
                &links,
            )
            .await?;
        Ok(done.map_or(AutoOutcome::Missed, AutoOutcome::Completed))
    }

    /// A merge of `task`'s PR into the default branch: a `claimed` or `blocked` task is
    /// completed (into `delivering` at Merged, or `done` when Merged is the last stage),
    /// whatever its review said. `None` when the setting is off or the task is elsewhere.
    ///
    /// The merge is read once: a task already at the project's last stage leaves the
    /// poller's work, so a completion whose guard lost a race (the task changed since it was
    /// read, an edit say) is not left to a later cycle. It is tried again here on a fresh
    /// read, while the task is still `claimed` or `blocked`, up to `MERGE_RETRIES` times;
    /// past that the error keeps the PR's ETag uncommitted.
    pub(super) async fn complete_on_merge(
        &self,
        task: &Task,
        number: i64,
        url: &str,
        merge_sha: Option<&str>,
    ) -> Result<Option<Task>, DeliveryError> {
        if !self.auto_complete_on(task).await? {
            return Ok(None);
        }
        let links = vec![url.to_string()];
        let mut current = task.clone();
        for _ in 0..MERGE_RETRIES {
            if !matches!(current.status, TaskStatus::Claimed | TaskStatus::Blocked) {
                return Ok(None);
            }
            if let Some(done) = self
                .system_complete(
                    &current,
                    &[TaskStatus::Claimed, TaskStatus::Blocked],
                    "Auto-completed: PR merged".into(),
                    format!(
                        "Auto-completed: PR merged. PR #{number} ({url}) was merged into the \
                         default branch while this task was still {}, so Axle completed it. \
                         Delivery tracking (release, deploy) carries on from here.",
                        current.status
                    ),
                    format!("Auto-completed by Axle: PR #{number} was merged. {url}"),
                    serde_json::json!({ "auto": "merged", "merge_commit_sha": merge_sha }),
                    &links,
                )
                .await?
            {
                return Ok(Some(done));
            }
            current = self
                .store
                .get_task(task.id)
                .await?
                .ok_or(TaskError::NotFound)?;
        }
        Err(TaskError::LeaseLost.into())
    }

    /// `task_complete`'s write on the owner's behalf: guarded by `from`, the owner session
    /// and the version read, with the thread note in the same transaction. `None` when the
    /// guard missed (the task moved since it was read).
    #[allow(clippy::too_many_arguments)]
    async fn system_complete(
        &self,
        task: &Task,
        from: &[TaskStatus],
        subject: String,
        body: String,
        summary: String,
        extra: serde_json::Value,
        links: &[String],
    ) -> Result<Option<Task>, DeliveryError> {
        let now = self.clock.now();
        let note = self.system_note(task, subject, body, false);
        let mut payload = serde_json::json!({
            "summary": summary,
            "changed_files": [],
            "tests": null,
            "links": links,
        });
        if let (Some(p), Some(e)) = (payload.as_object_mut(), extra.as_object()) {
            p.extend(e.clone());
        }
        let req = CompleteRequest {
            transition: TransitionRequest {
                task: task.id,
                from: from.to_vec(),
                to: Some(TaskStatus::Done),
                owner: task.owner_session_id,
                lease: LeaseUpdate::Clear,
                clear_owner: false,
                now,
                token: None,
                event: TaskEvent {
                    id: Uuid::now_v7(),
                    task_id: task.id,
                    at: now,
                    actor: Actor::Human,
                    kind: TaskEventKind::Done,
                    note: Some(summary),
                    payload: Some(payload),
                },
                plan_from: None,
                plan_to: None,
                message: Some(note.clone()),
                latest_plan: None,
                archive_plans: false,
                block: None,
                unblock: Some(self.unblock_rule()),
                version: Some(task.version),
                sanctioned: None,
            },
            link: None,
        };
        let Some(done) = self.store.complete_task(&req).await? else {
            return Ok(None);
        };
        let t = &done.transitioned;
        self.notifier().message_created(&note).await;
        self.publish_unblocked(&t.unblocked).await;
        self.notifier()
            .announce(
                &t.task,
                TaskEventKind::Done,
                req.transition.event.note.as_deref(),
                Actor::Human,
                None,
                &t.children_complete,
                &t.ancestors,
            )
            .await;
        Ok(Some(t.task.clone()))
    }

    /// The reverse path: `task` is `delivering` before Merged, and review threads opened after
    /// its completion are unresolved on the head. Back to `claimed` for its owner (a fresh
    /// lease), a high-importance note, a `reopened` event, and the review wake.
    async fn reopen_on_findings(
        &self,
        task: &Task,
        pr: &TaskPr,
        number: i64,
        v: &Verdict,
    ) -> Result<AutoOutcome, DeliveryError> {
        let own = self
            .store
            .task_stages(task.id)
            .await?
            .iter()
            .map(|r| r.stage)
            .max();
        if task.delivery_stage.max(own) >= Some(DeliveryStage::Merged)
            || task.owner_session_id.is_none()
        {
            return Ok(AutoOutcome::Nothing);
        }
        let Some(completed_at) = self
            .store
            .task_events(task.id)
            .await?
            .iter()
            .rev()
            .find(|e| completes_into_delivering(e))
            .map(|e| e.at)
        else {
            return Ok(AutoOutcome::Nothing);
        };
        let found = v.new_findings(completed_at);
        if found == 0 {
            return Ok(AutoOutcome::Nothing);
        }
        let now = self.clock.now();
        let threads = if found == 1 {
            "1 unresolved review thread".to_string()
        } else {
            format!("{found} unresolved review threads")
        };
        let note = self.system_note(
            task,
            format!(
                "Back to claimed: new review findings on PR #{number}{}",
                place(pr)
            ),
            format!(
                "Back to claimed: a review after this task was completed left {threads} on PR \
                 #{number}{} ({}). Address them (or resolve the threads), then complete the task \
                 again; Axle completes it by itself once the head is clean.",
                place(pr),
                pr.url
            ),
            true,
        );
        let req = TransitionRequest {
            task: task.id,
            from: vec![TaskStatus::Delivering],
            to: Some(TaskStatus::Claimed),
            owner: task.owner_session_id,
            lease: LeaseUpdate::Set(now + task.lease_ttl.unwrap_or(self.lease_ttl)),
            clear_owner: false,
            now,
            token: None,
            event: TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at: now,
                actor: Actor::Human,
                kind: TaskEventKind::Reopened,
                note: Some(format!(
                    "{threads} on PR #{number} after completion; back to claimed"
                )),
                payload: Some(serde_json::json!({
                    "number": number,
                    "head_sha": v.head_sha,
                    "threads": found,
                })),
            },
            plan_from: None,
            plan_to: None,
            message: Some(note.clone()),
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            version: Some(task.version),
            sanctioned: None,
        };
        let Some(back) = self.store.transition_task(&req).await? else {
            return Ok(AutoOutcome::Missed);
        };
        self.notifier().message_created(&note).await;
        self.notifier()
            .announce(
                &back.task,
                TaskEventKind::Reopened,
                req.event.note.as_deref(),
                Actor::Human,
                None,
                &back.children_complete,
                &back.ancestors,
            )
            .await;
        self.wake_for_github(&back.task, WakeTrigger::ReviewActivity)
            .await;
        Ok(AutoOutcome::Reopened(back.task))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::github::api::GqlResponse;
    use serde_json::json;

    const HEAD: &str = "324d055fd60a83401e6d79767ec44871d1ccf699";

    fn pull(reviews: Value, comments: Value, threads: Value, more: bool) -> GqlPull {
        let n = threads.as_array().map_or(0, Vec::len);
        let r: GqlResponse = serde_json::from_value(json!({ "data": { "repository": {
            "pullRequest": {
                "state": "OPEN", "isDraft": false, "headRefOid": HEAD,
                "author": { "login": "agent" },
                "reviews": { "nodes": reviews },
                "comments": { "nodes": comments },
                "reviewThreads": {
                    "totalCount": n, "pageInfo": { "hasNextPage": more }, "nodes": threads
                }
            }
        }}}))
        .unwrap();
        r.data.unwrap().repository.unwrap().pull_request.unwrap()
    }

    use serde_json::Value;

    /// A review by a GitHub App (`Bot`).
    fn review(who: &str, state: &str, sha: &str) -> Value {
        json!({ "state": state, "author": { "__typename": "Bot", "login": who },
                "commit": { "oid": sha } })
    }

    /// A review by a user with `assoc` to the repository.
    fn user_review(who: &str, assoc: &str, state: &str, sha: &str) -> Value {
        json!({ "state": state, "authorAssociation": assoc,
                "author": { "__typename": "User", "login": who }, "commit": { "oid": sha } })
    }

    fn thread(resolved: bool, outdated: bool, at: &str) -> Value {
        json!({ "isResolved": resolved, "isOutdated": outdated,
                "comments": { "nodes": [{ "createdAt": at }] } })
    }

    #[test]
    fn a_review_on_the_head_by_someone_else_counts() {
        let v = verdict(&pull(
            json!([review("codex", "COMMENTED", HEAD)]),
            json!([]),
            json!([thread(true, false, "2026-11-30T04:00:00Z")]),
            false,
        ));
        assert!(v.reviewed_on_head && v.clean(), "{v:?}");
        // The author's own reply (a COMMENTED review) is not a review.
        let v = verdict(&pull(
            json!([review("agent", "COMMENTED", HEAD)]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(!v.reviewed_on_head);
        // A review of an older commit says nothing of the head.
        let v = verdict(&pull(
            json!([review("codex", "APPROVED", "e2c79055aaaa")]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(!v.clean());
    }

    #[test]
    fn only_a_qualifying_reviewer_counts() {
        // Write access counts; a drive-by account, or one named like Codex, does not.
        let member = verdict(&pull(
            json!([user_review("alice", "MEMBER", "APPROVED", HEAD)]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(member.reviewed_on_head && member.proofs.len() == 1);
        for who in [
            user_review("stranger", "NONE", "APPROVED", HEAD),
            user_review("my-codex", "CONTRIBUTOR", "COMMENTED", HEAD),
            review("github-actions", "APPROVED", HEAD),
            user_review("agent", "OWNER", "APPROVED", HEAD),
        ] {
            let v = verdict(&pull(json!([who]), json!([]), json!([]), false));
            assert!(!v.reviewed_on_head, "{v:?}");
        }
        // An agent account named in the policy never counts.
        let p = pull(
            json!([review("agent-app", "APPROVED", HEAD)]),
            json!([]),
            json!([]),
            false,
        );
        let policy = ReviewPolicy {
            agent_identity: vec!["agent-app".into()],
            ..ReviewPolicy::default()
        };
        assert!(verdict(&p).reviewed_on_head);
        assert!(!verdict_with(&p, &policy).reviewed_on_head);
        // A review of an older head is a prior proof, carried only with the same diff.
        let old = verdict(&pull(
            json!([review("coderabbitai", "APPROVED", "e2c79055aaaa")]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(!old.reviewed_on_head && old.prior_proofs.len() == 1);
        let mut pr = pr(12, PrState::Open, CiState::Passing);
        assert!(!reviewed_on_head(&pr, &old));
        pr.review_marks.diff_head = Some(HEAD.into());
        pr.review_marks.diff_heads = vec!["e2c79055aaaa".into(), HEAD.into()];
        assert!(reviewed_on_head(&pr, &old));
    }

    #[test]
    fn a_bot_receipt_for_the_head_counts() {
        let receipt = "<!-- codex-review-receipt:v1 -->\n\nCodex Review: Didn't find any major \
                       issues.\n\n**Reviewed commit:** `324d055fd6`\n";
        let bot = json!([{ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
                           "body": receipt }]);
        let v = verdict(&pull(json!([]), bot, json!([]), false));
        assert!(v.clean(), "{v:?}");
        // The same words from a user (an agent) do not count.
        let user =
            json!([{ "author": { "__typename": "User", "login": "agent" }, "body": receipt }]);
        assert!(!verdict(&pull(json!([]), user, json!([]), false)).reviewed_on_head);
    }

    #[test]
    fn receipts_parse_both_codex_forms() {
        assert_eq!(
            receipt_commits("**Reviewed commit:** `7489CB6A99`"),
            ["7489cb6a99"]
        );
        assert!(receipt_commits("Reviewed commit: `abc`").is_empty());
        assert!(receipt_commits("Reviewed commit: see `7489cb6a99`").is_empty());
        let summary = "<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 \
                       {\"code_review\":{\"commit_sha\":\"7489cb6a991cf22bf68c6bf35b3335f8aed3522a\",\
                       \"has_any_findings\":true,\"status\":\"completed\"}} -->";
        assert_eq!(
            receipt_commits(summary),
            ["7489cb6a991cf22bf68c6bf35b3335f8aed3522a"]
        );
        assert!(receipt_commits(&summary.replace("completed", "running")).is_empty());
    }

    #[test]
    fn a_summary_counts_only_for_a_clean_round() {
        let summary = |findings: &str| {
            format!(
                "<!-- codex-review-state:v1 {{\"code_review\":{{\"commit_sha\":\"{HEAD}\",\
                 \"has_any_findings\":{findings},\"status\":\"completed\"}}}} -->"
            )
        };
        let bot = |body: String| {
            json!([{ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
                     "body": body }])
        };
        let v = verdict(&pull(json!([]), bot(summary("true")), json!([]), false));
        assert!(
            !v.reviewed_on_head,
            "a round with findings is not a clean receipt"
        );
        assert_eq!(v.codex_rounds.len(), 1);
        assert!(!v.codex_rounds[0].clean);
        let v = verdict(&pull(json!([]), bot(summary("false")), json!([]), false));
        assert!(v.reviewed_on_head && v.codex_rounds[0].clean);
    }

    #[test]
    fn a_request_after_codex_last_round_is_pending() {
        let comments = json!([
            { "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
              "body": "Reviewed commit: `e2c79055aaaa`", "createdAt": "2026-11-30T04:00:00Z" },
            { "author": { "__typename": "User", "login": "mario" },
              "body": "@codex review", "createdAt": "2026-11-30T05:00:00Z" }
        ]);
        let v = verdict(&pull(json!([]), comments.clone(), json!([]), false));
        assert!(v.request_pending);
        assert_eq!(v.last_round().map(|r| r.sha.as_str()), Some("e2c79055aaaa"));
        // Answered: a later round.
        let mut answered = comments.as_array().unwrap().clone();
        answered.push(
            json!({ "author": { "__typename": "Bot", "login": "chatgpt-codex-connector" },
            "body": format!("Reviewed commit: `{HEAD}`"), "createdAt": "2026-11-30T06:00:00Z" }),
        );
        let v = verdict(&pull(json!([]), json!(answered), json!([]), false));
        assert!(!v.request_pending && v.reviewed_on_head);
    }

    #[test]
    fn unresolved_threads_and_change_requests_block() {
        let reviewed = json!([review("codex", "COMMENTED", HEAD)]);
        let open = verdict(&pull(
            reviewed.clone(),
            json!([]),
            json!([thread(false, true, "2026-11-30T04:00:00Z")]),
            false,
        ));
        assert!(!open.clean(), "an outdated unresolved thread still blocks");
        let more = verdict(&pull(reviewed.clone(), json!([]), json!([]), true));
        assert!(!more.clean(), "threads beyond one read are unknown");
        let changes = verdict(&pull(
            json!([
                review("codex", "COMMENTED", HEAD),
                review("human", "CHANGES_REQUESTED", "e2c79055aaaa")
            ]),
            json!([]),
            json!([]),
            false,
        ));
        assert!(changes.changes_requested && !changes.clean());
    }

    #[test]
    fn a_conflicting_pr_is_never_clean() {
        let mut p = pull(
            json!([review("codex", "APPROVED", HEAD)]),
            json!([]),
            json!([]),
            false,
        );
        assert!(verdict(&p).clean());
        p.mergeable = Some("CONFLICTING".into());
        assert!(!verdict(&p).clean());
        p.mergeable = Some("UNKNOWN".into());
        assert!(verdict(&p).clean(), "unknown is not a conflict");
    }

    #[test]
    fn new_findings_are_unresolved_current_and_later() {
        let v = verdict(&pull(
            json!([]),
            json!([]),
            json!([
                thread(false, false, "2026-11-30T10:00:00Z"),
                thread(false, true, "2026-11-30T10:00:00Z"),
                thread(true, false, "2026-11-30T10:00:00Z"),
                thread(false, false, "2026-11-30T08:00:00Z"),
            ]),
            false,
        ));
        let since = time::macros::datetime!(2026-11-30 9:00 UTC);
        assert_eq!(v.new_findings(since), 1);
    }

    fn pr(n: i64, state: PrState, ci: CiState) -> TaskPr {
        use crate::domain::{PrLinkedBy, ProjectId, ReviewState, TaskId};
        TaskPr {
            task_id: TaskId::new(),
            project_id: ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(n),
            url: format!("https://github.com/acme/web/pull/{n}"),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some(format!("feat/{n}")),
            base_ref: Some("main".into()),
            head_sha: Some(HEAD.into()),
            title: None,
            state,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: ci,
            ci_failing: Vec::new(),
            checked_at: None,
            mergeable: Some("clean".into()),
            review_state: ReviewState::None,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 0,
            review_marks: Default::default(),
            linked_at: time::macros::datetime!(2026-11-28 10:00 UTC),
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
        }
    }

    fn clean_read() -> Option<Verdict> {
        Some(verdict(&pull(
            json!([review("codex", "APPROVED", HEAD)]),
            json!([]),
            json!([]),
            false,
        )))
    }

    #[test]
    fn stack_verdict_rules() {
        let open = |n| pr(n, PrState::Open, CiState::Passing);
        let merged = |n| pr(n, PrState::Merged, CiState::Passing);
        let closed = |n| pr(n, PrState::Closed, CiState::Passing);
        // Every open PR clean and green, the rest merged or closed: clean.
        assert_eq!(
            stack_verdict(&[
                (merged(1), None),
                (open(2), clean_read()),
                (open(3), clean_read()),
                (closed(4), None),
            ]),
            StackVerdict::Clean
        );
        // All merged or closed, one merged at least: merged.
        assert_eq!(
            stack_verdict(&[(merged(1), None), (closed(2), None), (merged(3), None)]),
            StackVerdict::Merged
        );
        // An open PR not read this cycle is never clean.
        assert_eq!(
            stack_verdict(&[(open(1), clean_read()), (open(2), None)]),
            StackVerdict::Pending(Some(2))
        );
        // A draft is never clean.
        let mut draft = clean_read().unwrap();
        draft.draft = true;
        assert_eq!(
            stack_verdict(&[(open(1), Some(draft))]),
            StackVerdict::Pending(Some(1))
        );
        // CI not green on one PR holds the stack.
        assert_eq!(
            stack_verdict(&[
                (open(1), clean_read()),
                (pr(2, PrState::Open, CiState::Failing), clean_read())
            ]),
            StackVerdict::Pending(Some(2))
        );
        // All closed: nothing to follow, pending.
        assert_eq!(
            stack_verdict(&[(closed(1), None), (closed(2), None)]),
            StackVerdict::Pending(None)
        );
        assert_eq!(stack_verdict(&[]), StackVerdict::Pending(None));
        // A read of another head says nothing of this one.
        let mut old = open(1);
        old.head_sha = Some("e2c79055aaaa".into());
        assert_eq!(
            stack_verdict(&[(old, clean_read())]),
            StackVerdict::Pending(Some(1))
        );
    }

    #[test]
    fn place_names_the_pr_only_in_a_stack() {
        let mut p = pr(109, PrState::Open, CiState::Passing);
        assert_eq!(place(&p), "");
        p.position = 5;
        p.of = 5;
        assert_eq!(place(&p), " (5 of 5)");
    }
}
