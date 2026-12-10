//! The projector: Axle's own records of what the forge says, written from each snapshot the
//! observer stores. It is the engine's half of what the old poller did besides its rules:
//! the PR row (state, head, base, title, mergeable, merge commit), the end of a merged or
//! closed PR's file reservations, conflict episodes, the CI word, changed files as `pr`
//! reservations, the review state, rounds and findings. It records state, never decides:
//! notes, wakes, review requests, retargets, completions and stage moves are the rules'
//! (`decide`), which run on the rows it writes.

use std::sync::Arc;

use super::forge::RecentChange;
use super::handle::EngineHandle;
use super::model::{CheckRollup, CheckState, CrState, ForgeRepo, MergeState, PrSnapshot, Verdict};
use super::review::ReviewService;
use crate::delivery::github::findings::{finding_title, severity_badge};
use crate::delivery::links::RepoRef;
use crate::domain::{CiState, FindingState, PrState, ReviewState, Task, TaskPr, TaskStatus};
use crate::service::delivery::github::{MAX_FAILING, ReviewFacts};
use crate::service::delivery::{DeliveryError, DeliveryService};
use crate::store::{FINDING_TEXT_MAX, NewFinding, cap_chars};

/// The longest check name kept in a failing list.
const CHECK_NAME_MAX: usize = 100;

pub struct Projector {
    delivery: Arc<DeliveryService>,
    reviewer: Arc<dyn ReviewService>,
    /// Where the fallback match's candidates go (the task page reads them).
    handle: Option<EngineHandle>,
}

/// The old REST list rows as recent changes.
pub fn recent_of(pulls: &[crate::delivery::github::api::PullRequest]) -> Vec<RecentChange> {
    pulls
        .iter()
        .map(|p| RecentChange {
            number: p.number,
            title: p.title.clone(),
            source_branch: p.head.ref_.clone(),
            open: p.state == "open" && p.merged_at.is_none(),
        })
        .collect()
}

/// `owner/name` the way Axle's PR rows hold it (lowercased by `RepoRef`).
pub fn row_repo(path: &str) -> String {
    RepoRef::parse(path).map_or_else(|| path.to_string(), |r| r.to_string())
}

/// The forge's merge state as the PR row's `mergeable` word (GitHub's REST words, which
/// `conflict_word` and the UI read).
pub fn mergeable_word(m: MergeState) -> &'static str {
    match m {
        MergeState::Clean => "clean",
        MergeState::Behind => "behind",
        MergeState::Conflict => "dirty",
        MergeState::Blocked => "blocked",
        MergeState::Unstable => "unstable",
        MergeState::Unknown => "unknown",
    }
}

/// The neutral snapshot as the PR row records it.
pub fn row_snapshot(s: &PrSnapshot) -> crate::store::PrSnapshot {
    let c = &s.change;
    crate::store::PrSnapshot {
        repo: row_repo(&s.repo.path),
        number: c.number,
        state: match c.state {
            CrState::Open => PrState::Open,
            CrState::Merged => PrState::Merged,
            CrState::Closed => PrState::Closed,
        },
        title: c.title.clone(),
        head_ref: cap_chars(&c.source_branch, 255),
        head_sha: cap_chars(&c.head_sha, 64),
        base_ref: cap_chars(&c.target_branch, 255),
        default_branch: c.default_branch.clone(),
        merged_at: c.merged_at,
        merge_commit_sha: c.merge_commit_sha.as_deref().map(|m| cap_chars(m, 64)),
        mergeable: Some(mergeable_word(c.merge_state).to_string()),
    }
}

/// The CI word and up to `MAX_FAILING` failing check names.
pub fn ci_of(s: &PrSnapshot) -> (CiState, Vec<String>) {
    let mut failing: Vec<String> = Vec::new();
    for c in s
        .checks
        .items
        .iter()
        .filter(|c| c.state == CheckState::Failing)
    {
        let name = cap_chars(&c.name, CHECK_NAME_MAX);
        if !failing.contains(&name) {
            failing.push(name);
        }
    }
    failing.truncate(MAX_FAILING);
    let state = match s.checks.rollup {
        CheckRollup::Failing => CiState::Failing,
        CheckRollup::Pending => CiState::Pending,
        CheckRollup::Passing => CiState::Passing,
        CheckRollup::None => CiState::None,
    };
    if state != CiState::Failing {
        failing.clear();
    }
    (state, failing)
}

/// Where reviews stand: any reviewer's latest change request wins over approvals.
pub fn review_state_of(s: &PrSnapshot) -> ReviewState {
    let v = |w: Verdict| s.reviews.items.iter().any(|r| r.verdict == w);
    if v(Verdict::ChangesRequested) {
        ReviewState::ChangesRequested
    } else if v(Verdict::Approved) {
        ReviewState::Approved
    } else if v(Verdict::Commented) {
        ReviewState::Commented
    } else {
        ReviewState::None
    }
}

/// The review facts of `s`: findings are review threads whose first comment carries a
/// severity badge (any author); one is answered once someone other than its author replied,
/// outdated once the forge no longer places it on a line.
pub fn review_facts(s: &PrSnapshot, reviewer: &dyn ReviewService) -> ReviewFacts {
    let mut findings = Vec::new();
    let mut settled = Vec::new();
    let mut present = Vec::new();
    for t in &s.threads.items {
        let (Some(id), Some(first)) = (t.number, t.first.as_ref()) else {
            continue;
        };
        present.push(id);
        let Some(severity) = severity_badge(&first.body) else {
            continue;
        };
        let author = first
            .author
            .as_ref()
            .map(|a| a.login.clone())
            .unwrap_or_default();
        findings.push(NewFinding {
            comment_id: id,
            severity,
            author: cap_chars(&author, FINDING_TEXT_MAX),
            title: cap_chars(&finding_title(&first.body), FINDING_TEXT_MAX),
            path: t.path.as_deref().map(|p| cap_chars(p, FINDING_TEXT_MAX)),
            line: t.line,
            url: first.url.clone(),
        });
        if t.outdated {
            settled.push((id, FindingState::Outdated));
        } else if t.repliers.iter().any(|r| *r != author) {
            settled.push((id, FindingState::Answered));
        }
    }
    ReviewFacts {
        state: review_state_of(s),
        codex_commits: reviewer.rounds(s).into_iter().map(|r| r.sha).collect(),
        findings,
        settled,
        present: s.threads.complete.then_some(present),
    }
}

/// The paths `s` changes (a renamed file names its old path too), and whether the list is
/// cut short.
pub fn files_of(s: &PrSnapshot) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    for f in &s.change.files {
        names.push(f.path.clone());
        names.extend(f.previous_path.clone());
    }
    (names, !s.change.files_complete)
}

impl Projector {
    pub fn new(delivery: Arc<DeliveryService>, reviewer: Arc<dyn ReviewService>) -> Self {
        Self {
            delivery,
            reviewer,
            handle: None,
        }
    }

    /// Hands the fallback match's candidates to `handle`.
    pub fn with_handle(mut self, handle: EngineHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// The fallback match over `repo`'s recently updated PRs: links what matches (its state
    /// follows from its own observation), and keeps the tasks with several matches as
    /// candidates.
    pub async fn link_recent(
        &self,
        repo: &ForgeRepo,
        recent: &[RecentChange],
    ) -> Result<(), DeliveryError> {
        let Some(r) = RepoRef::parse(&repo.path) else {
            return Ok(());
        };
        let several = self.delivery.link_fallback(&r, recent).await?;
        if let Some(h) = &self.handle {
            h.set_candidates(&r, several);
        }
        Ok(())
    }

    /// Records cross-task stack parents from the open PRs just observed (`snaps`): an open
    /// PR of another open task whose head branch is this PR's target is its parent; none
    /// clears it. A merged PR keeps its record (it follows that parent to the default
    /// branch); a PR not in `snaps` is left alone (a partial read says nothing of it).
    pub async fn sync_stack_parents(
        &self,
        repo: &ForgeRepo,
        snaps: &[PrSnapshot],
    ) -> Result<(), DeliveryError> {
        let repo_row = row_repo(&repo.path);
        let store = self.delivery.store();
        let rows = store.delivery_in_flight().await?;
        for child in rows.iter().filter(|f| f.pr.repo == repo_row) {
            let Some(snap) = snaps
                .iter()
                .find(|s| Some(s.change.number) == child.pr.number)
            else {
                continue;
            };
            if snap.change.state == CrState::Merged {
                continue;
            }
            let parent = (snap.change.state == CrState::Open)
                .then(|| {
                    rows.iter().find(|c| {
                        c.pr.repo == child.pr.repo
                            && c.task.id != child.task.id
                            && c.pr.state == PrState::Open
                            && !matches!(c.task.status, TaskStatus::Done | TaskStatus::Cancelled)
                            && c.pr.head_ref.as_deref() == Some(snap.change.target_branch.as_str())
                            && c.pr.number != child.pr.number
                    })
                })
                .flatten();
            match parent.and_then(|p| p.pr.number.map(|n| (p.task.id, n))) {
                Some((task, number)) => {
                    store
                        .set_pr_stack_parent(&child.pr.url, task, number)
                        .await?;
                }
                None => {
                    store.clear_pr_stack_parent(&child.pr.url).await?;
                }
            }
        }
        Ok(())
    }

    /// Writes what `snap` says to the PR row it is linked to (nothing for a PR no task
    /// holds). `previous` is the snapshot stored before it: the changed files are applied
    /// once per head (and target), when the adapter read them in full.
    pub async fn project(
        &self,
        snap: &PrSnapshot,
        previous: Option<&PrSnapshot>,
    ) -> Result<Option<Task>, DeliveryError> {
        let row = row_snapshot(snap);
        let Some(task) = self.delivery.apply_change(&row).await? else {
            return Ok(None);
        };
        if snap.change.state != CrState::Open {
            return Ok(Some(task));
        }
        let Some(pr) = self.row(&task, &row.repo, row.number).await? else {
            return Ok(Some(task));
        };
        let head = row.head_sha.as_str();
        let (state, failing) = ci_of(snap);
        self.delivery
            .record_ci(&task, &pr, head, state, failing)
            .await?;
        let new_head = previous.is_none_or(|p| {
            p.change.head_sha != snap.change.head_sha
                || p.change.target_branch != snap.change.target_branch
        });
        if new_head {
            let (names, truncated) = files_of(snap);
            self.delivery
                .apply_pr_files(&task, &pr, head, &names, truncated)
                .await?;
        }
        // The CI write may have moved the row; read it again for the review write.
        let pr = self.row(&task, &row.repo, row.number).await?.unwrap_or(pr);
        self.delivery
            .record_reviews(&task, &pr, review_facts(snap, &*self.reviewer))
            .await?;
        Ok(Some(task))
    }

    async fn row(
        &self,
        task: &Task,
        repo: &str,
        number: i64,
    ) -> Result<Option<TaskPr>, DeliveryError> {
        Ok(self
            .delivery
            .store()
            .task_prs(&[task.id])
            .await?
            .into_iter()
            .find(|p| p.repo == repo && p.number == Some(number)))
    }
}
