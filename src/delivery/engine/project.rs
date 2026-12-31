//! The projector: Axle's own records of what the forge says, written from each snapshot the
//! observer stores. It is the engine's half of what the old poller did besides its rules:
//! the PR row (state, head, base, title, mergeable, merge commit), the end of a merged or
//! closed PR's file reservations, conflict episodes, the CI word, changed files as `pr`
//! reservations, the review state, rounds and findings. It records state, never decides:
//! notes, wakes, review requests, retargets, completions and stage moves are the rules'
//! (`decide`), which run on the rows it writes.

use std::sync::Arc;

use super::auto_restack::{self, RestackAsk, RestackPlan, Restacker};
use super::forge::{Forge, ObserveError, RecentChange};
use super::handle::EngineHandle;
use super::model::{
    CheckRollup, CheckState, CrState, FieldSet, ForgeRepo, MergeState, PrSnapshot, SnapField,
    Verdict,
};
use super::restack;
use super::review::ReviewService;
use crate::delivery::github::findings::{finding_title, severity_badge};
use crate::delivery::links::RepoRef;
use crate::domain::{
    CiState, FindingState, HealthState, PrState, ReviewState, Task, TaskEventKind, TaskPr,
    TaskStatus,
};
use crate::events::{Event, EventBus};
use crate::service::delivery::github::{MAX_FAILING, ReviewFacts};
use crate::service::delivery::{DeliveryError, DeliveryService};
use crate::store::{
    ActionMode, ActionOutcome, BranchSide, DecisionKind, EngineActionWrite, InFlight,
};
use crate::store::{FINDING_TEXT_MAX, NewFinding, cap_chars};

/// The health scope of the read credential (project scopes are project ids).
pub const TOKEN_SCOPE: &str = "token";

/// Fields a restack or retarget reads: while one is stale, both wait for a full read.
const MOVE_FIELDS: FieldSet = FieldSet::of(&[SnapField::Head, SnapField::Base, SnapField::Commits]);

/// The engine log's idempotency key of the auto-restack of PR `url` onto parent head `tip`.
fn auto_restack_key(url: &str, tip: &str) -> String {
    format!("{}:{url}:{tip}", auto_restack::RULE)
}

/// What an auto-restack attempt leaves to the restack loop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Restacked {
    /// Axle pushed it and told the owner: claim the restack.
    Pushed,
    /// The note is the way.
    Note,
    /// The push may have landed: neither note nor claim; the next pass looks again.
    Retry,
}

/// Unclear push answers one restack retries before it falls back to the note.
const AMBIGUOUS_RETRIES: usize = 3;

/// What every auto-restack row of one decision shares.
struct RestackLog<'a> {
    key: crate::store::PrKey,
    seen: &'a str,
    child: &'a InFlight,
    live: bool,
    detail: serde_json::Value,
}

/// How an auto-restack decision is logged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Logged {
    Skip,
    Would,
    Done,
    Failed,
}

/// The longest check name kept in a failing list.
const CHECK_NAME_MAX: usize = 100;

pub struct Projector {
    delivery: Arc<DeliveryService>,
    reviewer: Arc<dyn ReviewService>,
    /// Where the fallback match's candidates go (the task page reads them).
    handle: Option<EngineHandle>,
    /// Relays the latest candidates so API replicas can render them too.
    events: Option<EventBus>,
    /// Answers whether a force-pushed parent's new head contains its old one.
    forge: Option<Arc<dyn Forge>>,
    /// Opens and closes PR follow-up subtasks (`service::delivery::followup`); none without.
    tasks: Option<Arc<crate::service::tasks::TaskService>>,
    /// Plans and performs `delivery.auto_restack`; none without (the note only).
    restacker: Option<Arc<dyn Restacker>>,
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

/// The PR row's `mergeable` word for `c`: GitHub's REST word `draft` for a draft (GitHub's
/// GraphQL folds it into a blocked merge state, which would hide it), except while the merge
/// state is a conflict or not known yet, which the conflict tracking reads
/// (`conflict_word`); else `mergeable_word`.
pub fn row_mergeable(c: &super::model::ChangeRequest) -> &'static str {
    match c.merge_state {
        MergeState::Conflict | MergeState::Unknown => mergeable_word(c.merge_state),
        _ if c.draft => "draft",
        m => mergeable_word(m),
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
        mergeable: Some(row_mergeable(c).to_string()),
        opened_at: c.opened_at,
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

/// Where reviews stand: by each reviewer's standing verdict (`Reviews::standing`), any
/// change request wins over approvals; with neither standing, any comment review. With
/// more than the last 100 reviews (`Reviews::complete` false) it reads those 100, so a
/// change request older than them is missed here; the rules do not count such a PR as
/// clean (`auto_complete::unclean`).
pub fn review_state_of(s: &PrSnapshot) -> ReviewState {
    let standing = s.reviews.standing();
    let v = |w: Verdict| standing.iter().any(|r| r.verdict == w);
    if v(Verdict::ChangesRequested) {
        ReviewState::ChangesRequested
    } else if v(Verdict::Approved) {
        ReviewState::Approved
    } else if s
        .reviews
        .items
        .iter()
        .any(|r| r.verdict == Verdict::Commented)
    {
        ReviewState::Commented
    } else {
        ReviewState::None
    }
}

/// The review facts of `s`: findings are review threads whose first comment carries a
/// severity badge (any author); one is answered once someone other than its author replied,
/// outdated once the forge no longer places it on a line. `cutoff` (`review.blocking_severity`)
/// tells which rounds were re-checks (`review::blocking_rounds`).
pub fn review_facts(
    s: &PrSnapshot,
    reviewer: &dyn ReviewService,
    cutoff: crate::domain::Severity,
) -> ReviewFacts {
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
    let rounds = reviewer.rounds(s);
    let blocking = super::review::blocking_rounds(&rounds, s, reviewer, cutoff);
    ReviewFacts {
        rechecks: super::review::rechecks(&blocking),
        next_counted: blocking.last().copied().unwrap_or(true),
        state: review_state_of(s),
        codex_clean_commits: rounds
            .iter()
            .filter(|r| r.clean)
            .map(|r| r.sha.clone())
            .collect(),
        codex_commits: rounds.into_iter().map(|r| r.sha).collect(),
        findings,
        settled,
        present: s.threads.complete.then_some(present),
    }
}

/// The paths `s` changes (a renamed file names its old path too), at most `MAX_PR_FILES`
/// of them as the old poller kept (a rename's two paths are never split), and whether the
/// list is cut short.
pub fn files_of(s: &PrSnapshot) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut cut = false;
    for f in &s.change.files {
        // A rename is reserved by both paths or, past the cap, not at all.
        let need = 1 + usize::from(f.previous_path.is_some());
        if names.len() + need > crate::store::MAX_PR_FILES {
            cut = true;
            break;
        }
        names.push(f.path.clone());
        names.extend(f.previous_path.clone());
    }
    (names, cut || !s.change.files_complete)
}

impl Projector {
    pub fn new(delivery: Arc<DeliveryService>, reviewer: Arc<dyn ReviewService>) -> Self {
        Self {
            delivery,
            reviewer,
            handle: None,
            events: None,
            forge: None,
            tasks: None,
            restacker: None,
        }
    }

    /// Restacks a child PR itself where `delivery.auto_restack` allows it.
    pub fn with_restacker(mut self, restacker: Arc<dyn Restacker>) -> Self {
        self.restacker = Some(restacker);
        self
    }

    /// Opens and closes PR follow-up subtasks with `tasks`.
    pub fn with_tasks(mut self, tasks: Arc<crate::service::tasks::TaskService>) -> Self {
        self.tasks = Some(tasks);
        self
    }

    /// The PR follow-ups after a projection (`DeliveryService::settle_followups`); a failure
    /// is logged, never the projection's.
    async fn settle_followups(&self, task: &Task, pr: Option<&TaskPr>, snap: &PrSnapshot) {
        let Some(tasks) = &self.tasks else { return };
        if let Err(e) = self
            .delivery
            .settle_followups(tasks, task, pr, snap, self.forge.as_deref())
            .await
        {
            eprintln!(
                "axl: PR follow-ups of {}#{}: {e}",
                snap.repo.path, snap.change.number
            );
        }
    }

    /// Records the GitHub source's health from one observation of `repo` (`err`: why it
    /// failed): the read credential's scope (`token`) for the env token's and limit errors,
    /// each project of the repo for access errors and for a failing App installation or
    /// stored token (the token stays healthy), and both back to healthy on success. A failure to record is logged by the caller.
    pub async fn report_health(
        &self,
        repo: &ForgeRepo,
        err: Option<&ObserveError>,
    ) -> Result<(), DeliveryError> {
        let d = &self.delivery;
        let projects = || async {
            let want = row_repo(&repo.path);
            Ok::<_, DeliveryError>(
                d.store()
                    .list_project_delivery()
                    .await?
                    .into_iter()
                    .filter(|p| {
                        p.github_enabled
                            && !p.stages.is_empty()
                            && p.repo.as_deref().map(row_repo).as_deref() == Some(want.as_str())
                    })
                    .map(|p| p.project_id.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        let token = |state: HealthState, until| d.set_health(TOKEN_SCOPE, state, until);
        match err {
            None => {
                token(HealthState::Ok, None).await?;
                for p in projects().await? {
                    d.set_health(&p, HealthState::Ok, None).await?;
                }
            }
            Some(ObserveError::NoCredential) => {
                token(HealthState::Missing, None).await?;
            }
            // An App installation or a stored token that fails (suspended, rejected, cannot
            // mint or open) concerns only the repositories it serves: their projects show
            // it, and the source stays healthy. The env or configured token is the source.
            Some(ObserveError::Credential { .. }) => {
                for p in projects().await? {
                    d.set_health(&p, HealthState::Rejected, None).await?;
                }
            }
            Some(ObserveError::InvalidCredential { credential })
                if credential == "App" || credential.starts_with("Stored ") =>
            {
                for p in projects().await? {
                    d.set_health(&p, HealthState::Rejected, None).await?;
                }
            }
            Some(ObserveError::InvalidCredential { .. }) => {
                token(HealthState::Rejected, None).await?;
            }
            Some(
                e @ (ObserveError::RateLimited { .. }
                | ObserveError::SecondaryLimit { .. }
                | ObserveError::BudgetCapped { .. }),
            ) => {
                token(HealthState::RateLimited, e.until()).await?;
            }
            Some(ObserveError::Transient(_)) => {
                token(HealthState::Unreachable, None).await?;
            }
            Some(ObserveError::NotFound | ObserveError::MissingPermission { .. }) => {
                for p in projects().await? {
                    d.set_health(&p, HealthState::NoAccess, None).await?;
                }
            }
            Some(
                ObserveError::Query { .. } | ObserveError::Decode | ObserveError::NotDirectory,
            ) => {}
        }
        Ok(())
    }

    /// Asks `forge` whether a parent's head moved by a force-push (`restack`).
    pub fn with_forge(mut self, forge: Arc<dyn Forge>) -> Self {
        self.forge = Some(forge);
        self
    }

    /// A parent PR force-pushed (its new head does not contain the head its row holds) with
    /// open PRs stacked on it: each PR stacked directly on it gets its own restack note,
    /// marker and wake, once per new parent tip (`claim_restack`). A PR higher up is told
    /// when the one below it is pushed again (that push is a rewrite too), so each owner
    /// pushes only its own branch, bottom up. A child whose task has no owner gets no note
    /// while a PR is stacked on it: nobody would push it, so the lowest-numbered PR above it
    /// is told instead and restacks its branch with its own. `false` when that could not be done
    /// in full (the containment could not be read, an owner could not be woken): the row is
    /// then left at its old head, so the next observation tries again.
    async fn restack(&self, snap: &PrSnapshot, rows: &[InFlight]) -> Result<bool, DeliveryError> {
        if snap.change.state != CrState::Open {
            return Ok(true);
        }
        let store = self.delivery.store();
        let repo = row_repo(&snap.repo.path);
        let number = snap.change.number;
        let new_head = snap.change.head_sha.as_str();
        let Some(parent) = rows.iter().find(|f| {
            f.pr.repo == repo && f.pr.number == Some(number) && f.pr.state == PrState::Open
        }) else {
            return Ok(true);
        };
        let (Some(old_head), Some(parent_ref)) =
            (parent.pr.head_sha.as_deref(), parent.pr.head_ref.as_deref())
        else {
            return Ok(true);
        };
        if old_head.eq_ignore_ascii_case(new_head) {
            return Ok(true);
        }
        let children = restack::stack_children(rows, parent, parent_ref);
        if children.is_empty() {
            return Ok(true);
        }
        // A fast-forward keeps the old head: nothing to restack.
        if snap
            .change
            .commits
            .iter()
            .any(|c| c.sha.eq_ignore_ascii_case(old_head))
        {
            return Ok(true);
        }
        let contained = match &self.forge {
            Some(f) => match f.contains(&snap.repo, old_head, new_head).await {
                Ok(c) => c,
                Err(_) => return Ok(false),
            },
            None => None,
        };
        if contained != Some(false) {
            return Ok(true);
        }
        let mut complete = true;
        // Each child with the ownerless branches (and their heads) below it, between it and
        // the parent.
        let mut work: Vec<(&InFlight, Vec<(String, String)>)> =
            children.into_iter().map(|c| (c, Vec::new())).collect();
        let mut seen = std::collections::HashSet::new();
        while let Some((child, mut branches)) = work.pop() {
            let (Some(child_number), Some(child_ref)) =
                (child.pr.number, child.pr.head_ref.as_deref())
            else {
                continue;
            };
            if !seen.insert(child.pr.url.as_str()) {
                continue;
            }
            let latest_child = store
                .pr_snapshot(&snap.repo.key(child_number))
                .await?
                .and_then(|stored| PrSnapshot::from_stored(&stored).ok());
            let child_head = latest_child
                .as_ref()
                .map(|latest| latest.change.head_sha.as_str())
                .or(child.pr.head_sha.as_deref());
            branches.push((
                child_ref.to_string(),
                child_head.unwrap_or_default().to_string(),
            ));
            // Nobody would push an ownerless branch: exactly one PR above it carries it (the
            // lowest number among those that reach an owner), so no two owners rewrite it; the
            // others are told once it is pushed. An ownerless branch with nothing above it
            // keeps its note in its own thread, for whoever claims the task.
            if child.task.owner_session_id.is_none()
                && child.task.owner_agent_id.is_none()
                && let Some(next) = restack::stack_children(rows, child, child_ref)
                    .into_iter()
                    .min_by_key(|c| (!restack::reaches_owner(rows, c, 16), c.pr.number))
            {
                work.push((next, branches));
                continue;
            }
            if child.pr.restack_sha.as_deref() == Some(new_head) {
                continue;
            }
            let current = store.task_prs(&[child.task.id]).await?;
            if current
                .iter()
                .any(|p| p.url == child.pr.url && p.restack_sha.as_deref() == Some(new_head))
            {
                continue;
            }
            // The owner was told to carry this ownerless branch and any ownerless branches
            // above it. Suppress a second note only when the rewritten head includes the
            // current head of the branch it is based on, as the owner's rebase command does.
            // The PR author and commit authors do not identify who pushed, so a carried note
            // alone is not enough to attribute this rewrite to the carrier.
            if let Some(above) = self
                .delivery
                .restack_carried(&child.task, child_number, parent_ref)
                .await?
            {
                let base_pr = rows.iter().find(|row| {
                    row.pr.url != parent.pr.url
                        && row.pr.repo == parent.pr.repo
                        && row.pr.state == PrState::Open
                        && row.pr.head_ref.as_deref() == Some(snap.change.target_branch.as_str())
                });
                if let (Some(base_pr), Some(forge)) = (base_pr, &self.forge)
                    && let Some(base_sha) = base_pr.pr.head_sha.as_deref()
                {
                    match forge.contains(&snap.repo, base_sha, new_head).await {
                        Ok(Some(true)) => {
                            let above: Vec<&str> = above.iter().map(String::as_str).collect();
                            self.delivery
                                .record_restack_marker(
                                    &child.task,
                                    child_number,
                                    &above,
                                    number,
                                    parent_ref,
                                    old_head,
                                    new_head,
                                )
                                .await?;
                            store.claim_restack(&child.pr.url, new_head).await?;
                            continue;
                        }
                        Err(_) => return Ok(false),
                        Ok(Some(false) | None) => {}
                    }
                }
            }
            if branches.len() == 1
                && self
                    .auto_restacked(
                        child,
                        (child_number, child_ref),
                        child_head,
                        (number, parent_ref),
                        (old_head, new_head),
                    )
                    .await?
            {
                store.claim_restack(&child.pr.url, new_head).await?;
                continue;
            }
            // The child may have been rebased onto this exact parent head before this
            // observation. Treat that as a completed restack so the parent projection can
            // advance instead of retrying forever because no old parent tip remains in the
            // child's history. Not with ownerless branches below it: they still need the note.
            if let (Some(forge), Some(child_head), 1) = (&self.forge, child_head, branches.len()) {
                match forge.contains(&snap.repo, new_head, child_head).await {
                    Ok(Some(true)) => {
                        self.delivery
                            .record_restack_marker(
                                &child.task,
                                child_number,
                                &[],
                                number,
                                parent_ref,
                                old_head,
                                new_head,
                            )
                            .await?;
                        store.claim_restack(&child.pr.url, new_head).await?;
                        continue;
                    }
                    Err(_) => return Ok(false),
                    Ok(Some(false) | None) => {}
                }
            }
            // Not with ownerless branches below it: those are the note's to carry.
            let auto = if branches.len() == 1 {
                self.auto_restack(
                    snap,
                    child,
                    (child_number, child_ref),
                    (
                        child_head,
                        latest_child
                            .as_ref()
                            .and_then(|c| c.change.cross_repository),
                    ),
                    (number, parent_ref),
                    (old_head, new_head),
                )
                .await?
            } else {
                Restacked::Note
            };
            match auto {
                Restacked::Pushed => {
                    store.claim_restack(&child.pr.url, new_head).await?;
                    continue;
                }
                // The push may have landed: no note until the next pass can tell.
                Restacked::Retry => {
                    complete = false;
                    continue;
                }
                Restacked::Note => {}
            }
            let branches: Vec<(&str, &str)> = branches
                .iter()
                .map(|(b, sha)| (b.as_str(), sha.as_str()))
                .collect();
            let Some(base_tip) = self
                .restack_base_tip(
                    &snap.repo,
                    &child.task,
                    child_number,
                    number,
                    parent_ref,
                    old_head,
                    branches.first().map_or("", |(_, head)| *head),
                )
                .await?
            else {
                complete = false;
                continue;
            };
            self.delivery
                .notify_restack(
                    &child.task,
                    child_number,
                    &branches,
                    number,
                    parent_ref,
                    (old_head, base_tip.as_deref()),
                    new_head,
                )
                .await?;
            if let Some(tasks) = &self.tasks {
                // The owner's restack note holds the exact commands for the whole chain.
                let facts = crate::mcp::defuse(&format!(
                    "Parent PR #{number} (`{}`) was force-pushed to `{}`. Run the commands in \
                     the \"Restack PR #{child_number}\" note in the task's thread.",
                    parent_ref.replace('`', ""),
                    &new_head[..new_head.len().min(7)]
                ));
                if let Err(e) = self
                    .delivery
                    .share_restack(
                        tasks,
                        &child.task,
                        &child.pr,
                        &snap.repo.key(child_number),
                        &facts,
                        new_head,
                    )
                    .await
                {
                    eprintln!(
                        "axl: restack follow-up of {}#{child_number}: {e}",
                        snap.repo.path
                    );
                }
            }
            if !self
                .delivery
                .wake_restack_owner(&child.task, new_head)
                .await?
            {
                complete = false;
                continue;
            }
            store.claim_restack(&child.pr.url, new_head).await?;
        }
        Ok(complete)
    }

    /// `delivery.auto_restack` for one child PR of a force-pushed parent: `true` when Axle
    /// restacked and pushed it (its owner is told), `false` when the restack note is still
    /// the way (off, shadow, the child moved since Axle saw it, not certain to apply cleanly,
    /// or any error: fail closed). Each decision but `off` goes to the engine log.
    async fn auto_restack(
        &self,
        snap: &PrSnapshot,
        child: &InFlight,
        (child_number, child_ref): (i64, &str),
        (child_head, cross_repository): (Option<&str>, Option<bool>),
        (parent_number, parent_ref): (i64, &str),
        (old_head, new_head): (&str, &str),
    ) -> Result<Restacked, DeliveryError> {
        let Some(restacker) = &self.restacker else {
            return Ok(Restacked::Note);
        };
        let store = self.delivery.store();
        let mode = crate::service::settings::effective(&**store, Some(child.task.project_id))
            .await?
            .auto_restack();
        if mode == "off" {
            return Ok(Restacked::Note);
        }
        let live = mode == "on";
        let Some(repo) = RepoRef::parse(&snap.repo.path) else {
            return Ok(Restacked::Note);
        };
        let seen = child.pr.head_sha.as_deref().unwrap_or_default();
        let ask = RestackAsk {
            repo: &repo,
            branch: child_ref,
            old_parent: old_head,
            new_parent: new_head,
            child_head: seen,
            deadline: std::time::Instant::now() + auto_restack::DEADLINE,
        };
        let log = RestackLog {
            key: snap.repo.key(child_number),
            seen,
            child,
            live,
            detail: serde_json::json!({
                "parent_number": parent_number,
                "old_parent_tip": old_head,
                "new_parent_tip": new_head,
            }),
        };
        let what = format!("restack #{child_number} onto #{parent_number}'s new head");
        let mut retry = false;
        let (outcome, reason, class) = if cross_repository != Some(false) {
            // The write names the branch in the parent's repository: a fork's branch of the
            // same name is not the PR's head.
            (
                Logged::Skip,
                format!("not {what}: its branch is not confirmed in this repository"),
                None,
            )
        } else if seen.is_empty() || !child_head.is_some_and(|h| h.eq_ignore_ascii_case(seen)) {
            // Never clobber a push Axle has not seen.
            (
                Logged::Skip,
                format!("not {what}: its head moved since Axle last saw it"),
                None,
            )
        } else {
            match tokio::time::timeout_at(ask.deadline.into(), restacker.plan(&ask)).await {
                Err(_) => (
                    Logged::Failed,
                    format!("not {what}: the check timed out"),
                    Some("deadline".to_string()),
                ),
                Ok(Err(class)) => (
                    Logged::Failed,
                    format!("not {what}: the check failed"),
                    Some(class),
                ),
                Ok(Ok(RestackPlan::Fallback(why))) => {
                    (Logged::Skip, format!("not {what}: {why}"), None)
                }
                Ok(Ok(RestackPlan::Clean { .. })) if !live => (
                    Logged::Would,
                    format!("would {what}: it applies cleanly"),
                    None,
                ),
                Ok(Ok(RestackPlan::Clean { commits, overlay })) => {
                    let built = tokio::time::timeout_at(
                        ask.deadline.into(),
                        restacker.build(&ask, &commits, &overlay),
                    )
                    .await;
                    match built {
                        Err(_) => (
                            Logged::Failed,
                            format!("not {what}: the rebuild timed out"),
                            Some("deadline".to_string()),
                        ),
                        Ok(Err(class)) => (
                            Logged::Failed,
                            format!("not {what}: the rebuild failed"),
                            Some(class),
                        ),
                        Ok(Ok(head)) => {
                            // The intent goes in before the branch moves, so a failure after a
                            // push that landed is found by `auto_restacked` (no row: no push).
                            self.log_restack(
                                &log,
                                Logged::Would,
                                &format!("{what}: pushing {head}"),
                                None,
                                Some(&head),
                            )
                            .await?;
                            // Not under the timeout: an update cut off in flight may still land.
                            match restacker.push(&ask, &head).await {
                                Ok(()) => {
                                    (Logged::Done, format!("{what}: pushed {head}"), Some(head))
                                }
                                // No answer, or a server error: GitHub may have moved the
                                // branch. Retried (recovered from the intent row if it did),
                                // up to `AMBIGUOUS_RETRIES` times, before the note.
                                Err(class)
                                    if matches!(
                                        class.as_str(),
                                        "unreachable" | "server" | "decode" | "unexpected"
                                    ) && self.ambiguous_pushes(&log).await?
                                        < AMBIGUOUS_RETRIES =>
                                {
                                    retry = true;
                                    (
                                        Logged::Failed,
                                        format!("{what}: the push may have landed; checking again"),
                                        Some(class),
                                    )
                                }
                                Err(class) => (
                                    Logged::Failed,
                                    format!("not {what}: the push failed"),
                                    Some(class),
                                ),
                            }
                        }
                    }
                }
            }
        };
        let done = outcome == Logged::Done;
        // On `Done` the third word is the pushed head, not an error class.
        let (class, pushed) = if done { (None, class) } else { (class, None) };
        let logged = self
            .log_restack(&log, outcome, &reason, class.as_deref(), pushed.as_deref())
            .await;
        match (logged, pushed) {
            (Err(e), Some(_)) => return Err(e.into()),
            (Err(e), None) => eprintln!(
                "axl: auto-restack log of {}#{child_number}: {e}",
                snap.repo.path
            ),
            (Ok(_), Some(pushed)) => {
                self.delivery
                    .note_auto_restacked(
                        &child.task,
                        child_number,
                        child_ref,
                        parent_number,
                        parent_ref,
                        (old_head, new_head),
                        &pushed,
                    )
                    .await?;
            }
            (Ok(_), None) => {}
        }
        Ok(if done {
            Restacked::Pushed
        } else if retry {
            Restacked::Retry
        } else {
            Restacked::Note
        })
    }

    /// How many pushes of this restack already ended without a clear answer.
    async fn ambiguous_pushes(&self, log: &RestackLog<'_>) -> Result<usize, DeliveryError> {
        let new_head = log.detail["new_parent_tip"].as_str().unwrap_or_default();
        Ok(self
            .delivery
            .store()
            .list_engine_actions(&crate::store::EngineActionFilter {
                idempotency_key: Some(auto_restack_key(&log.child.pr.url, new_head)),
                outcome: Some(ActionOutcome::Failed),
                include_terminal_skips: true,
                ..Default::default()
            })
            .await?
            .iter()
            .filter(|r| r.reason.ends_with("checking again"))
            .count())
    }

    /// One auto-restack row in the engine log; `pushed`: the rebuilt head it moves (or
    /// moved) the branch to.
    async fn log_restack(
        &self,
        log: &RestackLog<'_>,
        outcome: Logged,
        reason: &str,
        class: Option<&str>,
        pushed: Option<&str>,
    ) -> Result<(), crate::store::StoreError> {
        let (decision, out) = match outcome {
            Logged::Skip => (DecisionKind::Skip, ActionOutcome::Skipped),
            Logged::Would => (DecisionKind::Action, ActionOutcome::Pending),
            Logged::Done => (DecisionKind::Action, ActionOutcome::Done),
            Logged::Failed => (DecisionKind::Action, ActionOutcome::Failed),
        };
        let mut detail = log.detail.clone();
        detail["pushed"] = serde_json::json!(pushed);
        let new_head = log.detail["new_parent_tip"].as_str().unwrap_or_default();
        self.delivery
            .store()
            .record_engine_action(&EngineActionWrite {
                key: &log.key,
                head_sha: log.seen,
                rule: auto_restack::RULE,
                task_id: Some(log.child.task.id.as_uuid()),
                decision,
                action_kind: Some("restack"),
                idempotency_key: Some(&auto_restack_key(&log.child.pr.url, new_head)),
                reason,
                mode: if log.live {
                    ActionMode::Live
                } else {
                    ActionMode::Shadow
                },
                outcome: out,
                error_class: class,
                credential: None,
                detail: &detail,
                source: None,
                now: self.delivery.clock().now(),
            })
            .await
            .map(|_| ())
    }

    /// Whether Axle already pushed this child's restack onto `new_head`: a `Done` row in the
    /// engine log, or the intent row of a push whose head the child now has. Its note is
    /// posted again if it was lost (it is posted once), so a failure after the push never
    /// leaves the owner untold.
    async fn auto_restacked(
        &self,
        child: &InFlight,
        (child_number, child_ref): (i64, &str),
        child_head: Option<&str>,
        (parent_number, parent_ref): (i64, &str),
        (old_head, new_head): (&str, &str),
    ) -> Result<bool, DeliveryError> {
        if self.restacker.is_none() {
            return Ok(false);
        }
        let rows = self
            .delivery
            .store()
            .list_engine_actions(&crate::store::EngineActionFilter {
                idempotency_key: Some(auto_restack_key(&child.pr.url, new_head)),
                include_terminal_skips: true,
                ..Default::default()
            })
            .await?;
        let Some(pushed) = rows.iter().find_map(|r| {
            let pushed = r.detail["pushed"].as_str()?;
            (r.outcome == ActionOutcome::Done
                || child_head.is_some_and(|h| h.eq_ignore_ascii_case(pushed)))
            .then(|| pushed.to_string())
        }) else {
            return Ok(false);
        };
        self.delivery
            .note_auto_restacked(
                &child.task,
                child_number,
                child_ref,
                parent_number,
                parent_ref,
                (old_head, new_head),
                &pushed,
            )
            .await?;
        Ok(true)
    }

    /// The branch may have received ordinary commits after the last parent rewrite, without
    /// incorporating that rewrite. Use the newest recorded parent tip that is actually in
    /// the child's current history as the `--onto` starting point. `Some(None)`: none is
    /// (the child was rebased elsewhere), so the note asks for a manual restack; `None`: the
    /// forge could not say, try again.
    #[allow(clippy::too_many_arguments)]
    async fn restack_base_tip(
        &self,
        repo: &super::model::ForgeRepo,
        task: &Task,
        child_number: i64,
        parent_number: i64,
        parent_ref: &str,
        current_parent_tip: &str,
        child_head: &str,
    ) -> Result<Option<Option<String>>, DeliveryError> {
        let current = Some(Some(current_parent_tip.to_string()));
        let Some(forge) = &self.forge else {
            return Ok(current);
        };
        if child_head.is_empty() {
            return Ok(current);
        }
        let events = self
            .delivery
            .store()
            .task_events_of_kind(&[task.id], TaskEventKind::Restack)
            .await?;
        let relevant: Vec<_> = events
            .iter()
            .rev()
            .filter(|event| {
                event.payload.as_ref().is_some_and(|payload| {
                    payload["child_number"] == child_number
                        && payload["parent_ref"] == parent_ref
                        && (payload["rewrite_parent_number"] == parent_number
                            || payload["parent_number"] == parent_number)
                })
            })
            .collect();
        // With no earlier note there is no recorded parent-tip history to disambiguate.
        if relevant.is_empty() {
            return Ok(current);
        }
        // An unchanged child head since the preceding rewrite is the case `notify_restack`
        // already handles from event history: it reuses the upstream named by that note.
        if relevant.iter().any(|event| {
            event.payload.as_ref().is_some_and(|payload| {
                payload["new_parent_tip"] == current_parent_tip
                    && payload["first_head"]
                        .as_str()
                        .is_some_and(|head| head.eq_ignore_ascii_case(child_head))
            })
        }) {
            return Ok(current);
        }
        let mut candidates = vec![current_parent_tip.to_string()];
        for event in relevant {
            let Some(payload) = event.payload.as_ref() else {
                continue;
            };
            for key in ["new_parent_tip", "old_parent_tip"] {
                if let Some(tip) = payload[key].as_str()
                    && !candidates.iter().any(|seen| seen.eq_ignore_ascii_case(tip))
                {
                    candidates.push(tip.to_string());
                }
            }
        }
        for tip in candidates {
            match forge.contains(repo, &tip, child_head).await {
                Ok(Some(true)) => return Ok(Some(Some(tip))),
                Ok(Some(false)) => {}
                Ok(None) => return Ok(None),
                Err(_) => return Ok(None),
            }
        }
        // No recorded tip is in the child's history (it was rebased elsewhere): still tell
        // the owner rather than retry forever in silence, but with no command to run.
        Ok(Some(None))
    }

    /// The forge retargeted a stacked PR itself after its parent merged: its owner is told
    /// once, with the restack guidance, and its cross-task stack parent is cleared. Usually
    /// the old row base identifies the parent. If the PR was linked after GitHub had already
    /// retargeted it, use the recorded stack parent when its target is the default branch.
    async fn noticed_retarget(
        &self,
        snap: &PrSnapshot,
        rows: &[InFlight],
    ) -> Result<(), DeliveryError> {
        if snap.change.state != CrState::Open {
            return Ok(());
        }
        let store = self.delivery.store();
        let repo = row_repo(&snap.repo.path);
        let number = snap.change.number;
        let Some(child) = rows
            .iter()
            .find(|f| f.pr.repo == repo && f.pr.number == Some(number))
        else {
            return Ok(());
        };
        let target = snap.change.target_branch.as_str();
        let old_base = child.pr.base_ref.as_deref();
        let parent_number = match old_base {
            Some(old_base) if old_base != target => store
                .prs_by_branch(&repo, old_base, BranchSide::Head)
                .await?
                .into_iter()
                .find(|p| p.state == PrState::Merged)
                .and_then(|p| p.number),
            _ if snap.change.default_branch.as_deref() == Some(target) => {
                child.pr.stacked_on.map(|(_, number)| number)
            }
            _ => None,
        };
        let Some(parent_number) = parent_number else {
            return Ok(());
        };
        let all: Vec<PrSnapshot> = store
            .repo_pr_snapshots(snap.repo.forge.as_str(), &snap.repo.host, &snap.repo.path)
            .await?
            .iter()
            .filter_map(|s| PrSnapshot::from_stored(s).ok())
            .collect();
        let Some(parent_snap) = all.iter().find(|s| s.change.number == parent_number) else {
            return Ok(());
        };
        if parent_snap.change.state != CrState::Merged {
            return Ok(());
        }
        let chain = restack::merged_chain(&all, parent_snap);
        let landing = chain
            .last()
            .map_or(parent_snap.change.target_branch.as_str(), |p| {
                p.change.target_branch.as_str()
            });
        if landing != target {
            return Ok(());
        }
        let guidance =
            restack::restack_guidance(&chain, target, &child.pr.url, child.pr.head_ref.as_deref());
        self.delivery
            .notify_retarget(
                &child.task,
                number,
                parent_number,
                target,
                false,
                &guidance,
                &child.pr.url,
            )
            .await?;
        store.clear_pr_stack_parent(&child.pr.url).await?;
        Ok(())
    }

    /// Hands the fallback match's candidates to `handle`.
    pub fn with_handle(mut self, handle: EngineHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = Some(events);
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
        if let Some(tasks) = &self.tasks {
            // A triage failure is logged, never the fallback match's.
            if let Err(e) = self
                .delivery
                .triage_unlinked(tasks, self.forge.as_deref(), repo, &r, recent)
                .await
            {
                eprintln!("axl: unlinked-PR triage of {r} failed: {e}");
            }
        }
        let mut refresh = self
            .handle
            .as_ref()
            .map_or_else(Vec::new, |h| h.candidate_task_ids(&r));
        for (task, _) in &several {
            if !refresh.contains(task) {
                refresh.push(*task);
            }
        }
        if let Some(h) = &self.handle {
            h.set_candidates(&r, several.clone());
        }
        if let Some(events) = &self.events {
            events
                .emit(Event::EngineCandidates {
                    repo: r.to_string(),
                    candidates: several,
                    refresh,
                })
                .await;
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
    /// holds). `previous` is the snapshot stored before it. What is pending is read from the
    /// PR row and the task's records, never from `previous` alone: the snapshot is stored
    /// before it is projected, so a projection that failed part-way would otherwise never
    /// be tried again.
    ///
    /// - Stack upkeep (restack, a retarget the forge made) is due while the row's head or
    ///   base differs from the snapshot's; it runs before the row moves, and a restack that
    ///   could not finish leaves the row where it was, so the next pass tries again.
    /// - The changed files are applied when the head their reservations were last recorded
    ///   at is not this head (a PR linked after it was observed, or a failed write), or the
    ///   head or target moved since `previous`, or this snapshot holds the forge's own file
    ///   list (`files_listed`) and the reservations at this head were recorded from a
    ///   stand-in (the query's first page, kept when the files read failed). A listed list
    ///   is applied once at its head, however incomplete (an oversized PR) it is.
    ///
    /// Once an open PR's rows are written, the task's wait on the owner's merge follows the
    /// stack as the board badge judges it (`super::waits::reading`); a merged or closed PR
    /// ends it in `DeliveryService::apply_change`, before its row moves.
    pub async fn project(
        &self,
        snap: &PrSnapshot,
        previous: Option<&PrSnapshot>,
    ) -> Result<Option<Task>, DeliveryError> {
        let task = self.project_rows(snap, previous).await?;
        if snap.change.state == CrState::Open
            && let Some(task) = &task
        {
            let github_host = (snap.repo.forge == super::model::ForgeKind::Github)
                .then_some(snap.repo.host.as_str());
            super::waits::reading(
                &**self.delivery.store(),
                task.id,
                &**self.delivery.clock(),
                github_host,
            )
            .await?;
        }
        Ok(task)
    }

    /// `project` without the wait step.
    async fn project_rows(
        &self,
        snap: &PrSnapshot,
        previous: Option<&PrSnapshot>,
    ) -> Result<Option<Task>, DeliveryError> {
        let row = row_snapshot(snap);
        if snap.change.state == CrState::Open {
            let rows = self.delivery.store().delivery_in_flight().await?;
            let moved = rows.iter().any(|f| {
                f.pr.repo == row.repo
                    && f.pr.number == Some(row.number)
                    && (f.pr.head_sha.as_deref() != Some(row.head_sha.as_str())
                        || f.pr.base_ref.as_deref() != Some(row.base_ref.as_str()))
            });
            // A webhook patch moved the head or base with the commits unknown: the restack,
            // retarget and their compare wait for the full read, and the row keeps its old
            // head and base until then, so that read still sees the move.
            if !snap.stale.intersection(MOVE_FIELDS).is_empty() {
                if moved {
                    return Ok(None);
                }
            } else {
                if moved && !self.restack(snap, &rows).await? {
                    return Ok(None);
                }
                self.noticed_retarget(snap, &rows).await?;
            }
        }
        let Some(task) = self.delivery.apply_change(&row).await? else {
            return Ok(None);
        };
        if snap.change.state != CrState::Open {
            self.settle_followups(&task, None, snap).await;
            return Ok(Some(task));
        }
        let Some(pr) = self.row(&task, &row.repo, row.number).await? else {
            return Ok(Some(task));
        };
        let head = row.head_sha.as_str();
        // A field a webhook patch left stale is not written: the full read writes it.
        let fresh = |f: SnapField| !snap.stale.contains(f);
        if fresh(SnapField::Checks) {
            let (state, failing) = ci_of(snap);
            self.delivery
                .record_ci(&task, &pr, head, state, failing)
                .await?;
        }
        // The merge-queue entry the board and task page show ("Queued #N"). A snapshot
        // that did not read the queue (GitHub refused the fields) leaves the row as it is.
        if snap.merge_queue.is_some() && fresh(SnapField::Queue) {
            let queue = snap.queued().map(|e| crate::domain::PrQueue {
                state: e.state.as_str().to_string(),
                position: e.position,
            });
            self.delivery
                .record_queue(&task, &pr, head, queue, snap.taken_at)
                .await?;
        }
        let new_head = previous.is_none_or(|p| {
            p.change.head_sha != snap.change.head_sha
                || p.change.target_branch != snap.change.target_branch
        });
        let applied = self.files_head(&task, &row.repo, row.number).await?;
        let stale = match &applied {
            Some((at, listed)) => at != head || (snap.change.files_listed && !listed),
            None => true,
        };
        if (new_head || stale) && fresh(SnapField::Files) {
            let (names, truncated) = files_of(snap);
            self.delivery
                .apply_pr_files(
                    &task,
                    &pr,
                    head,
                    &names,
                    truncated,
                    snap.change.files_listed,
                )
                .await?;
        }
        // Older snapshots may have a listed file set without hunks. Re-read those once;
        // the forge snapshot will then carry the hunks at this same head and target.
        // PR patch ranges have no known merge-base SHA, so they cannot participate in
        // range comparisons. Still record them at a new PR head: this replaces a stale
        // hook set from the previous head when the branch was pushed without the hook.
        // The unknown base keeps the PR set out of comparisons, and a hook set at this
        // same head remains preferred if it arrives later.
        if fresh(SnapField::Files)
            && let Some(set) = &snap.change.hunks
            && (new_head || stale || previous.is_none_or(|p| p.change.hunks.is_none()))
        {
            let write = crate::store::BranchHunksWrite {
                task: task.id,
                branch: &snap.change.source_branch,
                head,
                source: crate::store::HunkSource::Pr,
                set,
                observed: snap.taken_at,
                now: self.delivery.clock().now(),
            };
            let before = self.delivery.region_partners(task.id).await;
            // Hunks are a hint: a failed write never fails the observation.
            match self.delivery.store().record_branch_hunks(&write).await {
                Ok(true) => self.delivery.region_overlap_notes(task.id, &before).await,
                Ok(false) => {}
                Err(e) => eprintln!(
                    "axl: engine: storing PR hunks of task {} failed: {e}",
                    task.id
                ),
            }
        }
        // The CI write may have moved the row; read it again for the review write.
        let pr = self.row(&task, &row.repo, row.number).await?.unwrap_or(pr);
        // The reviewer under the project's review settings (`review.reviewer_login`).
        let settings =
            crate::service::settings::effective(&**self.delivery.store(), Some(task.project_id))
                .await?;
        let configured = self.reviewer.configured(
            &crate::delivery::github::findings::ReviewerConfig::from_settings(&settings),
        );
        let reviewer: &dyn ReviewService = configured.as_deref().unwrap_or(&*self.reviewer);
        if fresh(SnapField::Reviews) {
            self.delivery
                .record_reviews(
                    &task,
                    &pr,
                    review_facts(snap, reviewer, settings.blocking_severity()),
                )
                .await?;
        }
        self.settle_followups(&task, Some(&pr), snap).await;
        Ok(Some(task))
    }

    /// The head this PR's file reservations were last recorded at (its newest `pr_paths`
    /// event; `None`: never, or cleared since), and whether that list was the forge's own
    /// (`PrPathsWrite::listed`).
    async fn files_head(
        &self,
        task: &Task,
        repo: &str,
        number: i64,
    ) -> Result<Option<(String, bool)>, DeliveryError> {
        Ok(self
            .delivery
            .store()
            .task_events(task.id)
            .await?
            .iter()
            .rev()
            .filter(|e| e.kind == TaskEventKind::PrPaths)
            .filter_map(|e| e.payload.as_ref())
            .find(|p| {
                p["number"].as_i64() == Some(number)
                    && p["repo"]
                        .as_str()
                        .is_none_or(|r| r.eq_ignore_ascii_case(repo))
            })
            .and_then(|p| {
                let listed = p["listed"].as_bool().unwrap_or(false);
                p["head_sha"].as_str().map(|h| (h.to_string(), listed))
            }))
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

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;
    use crate::delivery::engine::model::{Access, Review};
    use crate::delivery::engine::review::tests::{person, snapshot};

    fn review(who: &str, verdict: Verdict, min: u8) -> Review {
        Review {
            id: None,
            reviewer: person(who, false),
            access: Access::Member,
            verdict,
            head_sha: Some("aaaaaaaa1".into()),
            submitted_at: Some(
                datetime!(2026-12-09 10:00 UTC) + time::Duration::minutes(min.into()),
            ),
            comments: Some(0),
        }
    }

    #[test]
    fn review_state_follows_each_reviewers_standing_verdict() {
        let mut s = snapshot("aaaaaaaa1");
        assert_eq!(review_state_of(&s), ReviewState::None);
        s.reviews.items = vec![review("rev", Verdict::Commented, 0)];
        assert_eq!(review_state_of(&s), ReviewState::Commented);
        // A change request, then the same reviewer's approval: approved.
        s.reviews.items = vec![
            review("rev", Verdict::ChangesRequested, 0),
            review("rev", Verdict::Approved, 5),
            review("rev", Verdict::Commented, 9),
        ];
        assert_eq!(review_state_of(&s), ReviewState::Approved);
        // Another reviewer's standing change request wins over the approval.
        s.reviews
            .items
            .push(review("other", Verdict::ChangesRequested, 10));
        assert_eq!(review_state_of(&s), ReviewState::ChangesRequested);
        // Dismissed, it no longer stands.
        s.reviews
            .items
            .push(review("other", Verdict::Dismissed, 11));
        assert_eq!(review_state_of(&s), ReviewState::Approved);
        // Without times, the forge's order (oldest first) decides.
        let untimed = |v| Review {
            submitted_at: None,
            ..review("rev", v, 0)
        };
        s.reviews.items = vec![
            untimed(Verdict::ChangesRequested),
            untimed(Verdict::Approved),
        ];
        assert_eq!(review_state_of(&s), ReviewState::Approved);
        s.reviews.items = vec![
            review("rev", Verdict::Approved, 0),
            untimed(Verdict::ChangesRequested),
        ];
        assert_eq!(review_state_of(&s), ReviewState::ChangesRequested);
    }
}
