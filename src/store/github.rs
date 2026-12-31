//! Delivery's GitHub source: PR snapshots, CI and review writes.

use time::OffsetDateTime;

use crate::domain::{
    Actor, CiState, DeliveryStage, FindingState, MergeMethod, Message, PrState, ProjectDelivery,
    ProjectId, ReviewState, Severity, Task, TaskEvent, TaskEventKind, TaskId, TaskPr, TaskStatus,
};

/// An async merge accepted by GitHub for this task's linked PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPrMerge {
    pub pr_url: String,
    pub uuid: String,
    pub head_sha: String,
    pub method: MergeMethod,
}

/// A task the delivery engine follows (see `Store::delivery_in_flight`).
#[derive(Debug, Clone)]
pub struct InFlight {
    /// The task. A late link's row (`late_link`) carries the task's own stage as its
    /// `delivery_stage`, the stage delivery follows that PR from, not the stage it shows.
    pub task: Task,
    pub pr: TaskPr,
    pub delivery: ProjectDelivery,
    pub waiting_since: OffsetDateTime,
    /// The merge commit the task's Merged stage recorded (its detail's `sha`), if any: the
    /// last merge into the default branch, which Released and Deployed follow.
    pub merged_sha: Option<String>,
}

/// Whether `pr` is a legacy late link of the `done` task `task` that delivery still follows:
/// a numbered PR linked after `done_at`, and not closed unmerged. New late links with
/// delivery stages enter `delivering` in the link transaction; this path preserves tracking
/// for rows written by older versions. The SQL of `Store::delivery_in_flight` and
/// `Store::advance_stage` states the same legacy rule.
pub fn late_link(task: &Task, pr: &TaskPr) -> bool {
    task.status == TaskStatus::Done
        && pr.number.is_some()
        && pr.state != PrState::Closed
        && task.done_at.is_some_and(|done| pr.linked_at > done)
}

/// One linked PR row, with what decides whether the delivery engine follows it (see
/// `Store::followed_pr_repos`).
#[derive(Debug, Clone)]
pub struct LinkedRepoRow {
    /// The project the PR row names (its repository's project).
    pub project_id: ProjectId,
    /// `owner/name`.
    pub repo: String,
    pub status: TaskStatus,
    pub stage: Option<DeliveryStage>,
    /// The furthest stage the task's own PRs reached (its `task_stages`), never a parent's
    /// derived `stage`: a late link is followed until this one reaches the last stage.
    pub own: Option<DeliveryStage>,
    pub updated_at: OffsetDateTime,
    /// The row is a late link of a done task (`late_link`).
    pub late: bool,
    /// The task's project's enabled stages.
    pub stages: Vec<DeliveryStage>,
}

impl LinkedRepoRow {
    /// Whether `delivery_in_flight`, or `delivery_settled(since)`, lists this row.
    pub fn followed(&self, since: OffsetDateTime) -> bool {
        let Some(last) = self.stages.iter().copied().max() else {
            return false;
        };
        let at_last = self.stage.is_some_and(|s| s >= last);
        let open = !matches!(self.status, TaskStatus::Done | TaskStatus::Cancelled);
        let own_at_last = self.own.is_some_and(|s| s >= last);
        // `delivery_rows(None)` keeps an active task at any stage (a task can reach its
        // project's last stage on linking, while its PR still needs CI and reviews read).
        let in_flight = open || (self.late && !own_at_last);
        let settled = self.status != TaskStatus::Cancelled
            && self.updated_at >= since
            && (at_last || self.status == TaskStatus::Done);
        in_flight || settled
    }
}

/// The followed rows' `(project, repo)` pairs, deduped, in order.
pub fn followed_pairs(rows: Vec<LinkedRepoRow>, since: OffsetDateTime) -> Vec<(ProjectId, String)> {
    let mut out: Vec<(ProjectId, String)> = Vec::new();
    for r in rows.into_iter().filter(|r| r.followed(since)) {
        let pair = (r.project_id, r.repo);
        if !out.contains(&pair) {
            out.push(pair);
        }
    }
    out
}

/// Which end of a PR `Store::prs_by_branch` matches a branch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchSide {
    /// The PR's head branch: a stacked PR's parents.
    Head,
    /// The PR's base branch: a PR's stacked children.
    Base,
}

/// The longest PR title stored.
pub const PR_TITLE_MAX: usize = 200;

/// `s` cut to at most `max` characters.
pub fn cap_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// What GitHub says of a PR (see `Store::update_pr_snapshot`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSnapshot {
    /// `owner/name`.
    pub repo: String,
    pub number: i64,
    pub state: PrState,
    pub title: String,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    /// The repo's default branch, as GitHub reported it with the PR.
    pub default_branch: Option<String>,
    pub merged_at: Option<OffsetDateTime>,
    pub merge_commit_sha: Option<String>,
    /// `mergeable_state`, only from the single-PR endpoint (`None` keeps the stored word).
    pub mergeable: Option<String>,
    /// When the PR was opened (GitHub's `createdAt`; `None` keeps the stored time). The
    /// task's first push is the earlier of it and the link (`task_flow.first_push_at`).
    pub opened_at: Option<OffsetDateTime>,
}

/// A merge-queue reading to record on a PR row (see `Store::set_pr_queue`).
#[derive(Debug, Clone)]
pub struct PrQueueWrite {
    pub task: TaskId,
    /// The PR's `owner/name` and number: the row written.
    pub repo: String,
    pub number: i64,
    /// The head the reading was taken at: written only while the row is at it.
    pub head_sha: String,
    /// The entry (`None`: not queued).
    pub queue: Option<crate::domain::PrQueue>,
    /// When the reading was taken: an older reading than the stored one is not written.
    pub observed_at: OffsetDateTime,
}

/// The merge-queue entry a PR row shows: its stored state and position, only while the
/// reading's head is the row's head (a push after it takes the PR out of the queue).
pub fn pr_queue_of(
    state: Option<String>,
    position: Option<i64>,
    at_head: Option<&str>,
    head: Option<&str>,
) -> Option<crate::domain::PrQueue> {
    match (state, position, at_head, head) {
        (Some(state), Some(position), Some(a), Some(h)) if a.eq_ignore_ascii_case(h) => {
            Some(crate::domain::PrQueue { state, position })
        }
        _ => None,
    }
}

/// A CI reading to record (see `Store::set_ci`).
#[derive(Debug, Clone)]
pub struct CiWrite {
    pub task: TaskId,
    /// The PR's `owner/name` and number: the row written (two PRs of a task can share a head).
    pub repo: String,
    pub number: i64,
    pub head_sha: String,
    pub state: CiState,
    /// Up to 5 failing check names.
    pub failing: Vec<String>,
    /// The thread note posted on a change to `failing` (once per head SHA).
    pub note: Option<Message>,
    pub now: OffsetDateTime,
}

/// What `set_ci` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CiWritten {
    pub previous: CiState,
    /// The state word changed (`ci_changed` was appended).
    pub changed: bool,
    /// The failing note was posted.
    pub noted: bool,
}

/// Review state and the newest posted ids (see `Store::record_review`).
#[derive(Debug, Clone)]
pub struct ReviewWrite {
    pub task: TaskId,
    pub number: i64,
    pub review_state: ReviewState,
    pub comment_cursor: i64,
    pub review_cursor: i64,
    /// The review rounds counted on the PR (`None`: not read this time). Without `recount`
    /// the stored count never goes down.
    pub rounds: Option<i64>,
    /// Whether the engine counts the PR's next round toward `review.max_rounds`
    /// (`ReviewMarks::next_counted`; `None`: not read this time, the stored value stays).
    pub next_counted: Option<bool>,
    /// With `rounds` and `next_counted`, `rounds` is the engine's full recount of the PR as
    /// it read the row in `RecountBase`: it replaces the stored count, lower too (a counted
    /// round became a re-check once its findings were all rejected), but only while the row
    /// still holds that base (no request reserved and no commit observed since; otherwise
    /// it only raises the count). `None`: `rounds` only raises the count.
    pub recount: Option<RecountBase>,
    /// The PR's `owner/name`, which findings are recorded under.
    pub repo: String,
    /// Commits this read says Codex reviewed (a review's commit, a receipt in the
    /// conversation): added to the PR's `codex_commits`, each once.
    pub codex_commits: Vec<String>,
    /// Those of `codex_commits` whose round was clean: added to the PR's
    /// `codex_clean_commits`, each once; a commit of `codex_commits` not among them leaves
    /// it (`domain::merge_clean_commits`).
    pub codex_clean_commits: Vec<String>,
    /// New review comments with a severity badge (one already recorded is left alone).
    pub findings: Vec<NewFinding>,
    /// Findings that are settled now: `(comment id, state)`. Only an open finding moves.
    pub settled: Vec<(i64, FindingState)>,
    /// The thread note with the new reviews and comments, if there are any to tell.
    pub note: Option<Message>,
    pub now: OffsetDateTime,
}

/// The linked PR's row as an authoritative recount read it (`ReviewWrite::recount`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecountBase {
    pub rounds: i64,
    pub requested_head: Option<String>,
    pub codex_commits: Vec<String>,
}

/// Whether `w` is an authoritative recount (`ReviewWrite::recount`) whose base still holds
/// the commits stored now (`known`), and its base: the SQL checks the rest of it (the stored
/// count and requested head) in the same statement that writes the count.
pub(crate) fn recount_base<'a>(
    w: &'a ReviewWrite,
    known: &[String],
) -> (bool, Option<&'a RecountBase>) {
    let base = w
        .recount
        .as_ref()
        .filter(|_| w.rounds.is_some() && w.next_counted.is_some());
    (base.is_some_and(|b| b.codex_commits == known), base)
}

/// One of the marks Axle keeps on a linked PR to request review rounds itself (see
/// `Store::mark_review`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewMark {
    /// Claims `head` for a `@codex review` Axle is about to post: only while the PR is open
    /// at `head` and no request was claimed for it. `review_rounds` becomes at least `rounds`.
    Request { head: String, rounds: i64 },
    /// Claims `head` again for a replacement `@codex review` after the request on it went
    /// unanswered (the engine's timeout re-request): only while the PR is open at `head`;
    /// `review_rounds` becomes at least `rounds`. The engine's send key (one per lapsed
    /// request) is what keeps it from being posted twice.
    Rerequest { head: String, rounds: i64 },
    /// The replacement request `Rerequest` claimed on `head` was posted: opens its review
    /// round on the timeline (only while the PR is open at `head` and `head` is still the
    /// requested head). Written after the post, so a failed one leaves the unanswered round
    /// open, and one that a push overtook opens none.
    Rerequested { head: String, rounds: i64 },
    /// Gives back the claim on `head` (the post failed): `review_rounds` goes back to
    /// `rounds`, the count before the claim.
    Unrequest { head: String, rounds: i64 },
    /// `head` needed a round while Axle had no write token: only once per head, while the
    /// PR is open at `head`.
    Wanted { head: String },
    /// A round was due at the cap: the PR never auto-completes. Once per PR.
    CapReached,
    /// The "review cap reached" comment is posted: once per PR.
    CapNoted,
    /// Gives back `CapNoted` (the post failed), so a later cycle tries again.
    CapUnnoted,
    /// The patch hash of `head` (the last reviewed head, or one a review is carried forward
    /// to): only while the PR is open at `head` and the stored one differs.
    Diff { head: String, hash: String },
}

/// A guarded write of one `ReviewMark` on `task`'s linked PR `number`, with the thread note
/// to post if it applies.
#[derive(Debug, Clone)]
pub struct ReviewMarkWrite {
    pub task: TaskId,
    /// The PR's `owner/name` and number: a task may link PRs with one number in two
    /// repositories.
    pub repo: String,
    pub number: i64,
    pub mark: ReviewMark,
    pub note: Option<Message>,
    /// When the mark is written: a review round's start or end on the timeline.
    pub at: OffsetDateTime,
}

/// A review comment with a severity badge, to record (see `ReviewWrite::findings`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFinding {
    pub comment_id: i64,
    pub severity: Severity,
    /// Capped at `FINDING_TEXT_MAX` characters.
    pub author: String,
    pub title: String,
    pub path: Option<String>,
    pub line: Option<i64>,
    pub url: Option<String>,
}

/// The longest finding title, author or path stored.
pub const FINDING_TEXT_MAX: usize = 200;

/// The `ci_changed` event of a CI write.
/// The `ci_changed` event of `w` on PR `number`.
pub(crate) fn ci_changed_event(w: &CiWrite, number: Option<i64>) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: w.task,
        at: w.now,
        actor: Actor::Human,
        kind: TaskEventKind::CiChanged,
        note: Some(format!("CI {} (from GitHub)", w.state.as_str())),
        payload: Some(serde_json::json!({
            "state": w.state.as_str(),
            "head_sha": w.head_sha,
            "failing": w.failing,
            "number": number,
        })),
    }
}
