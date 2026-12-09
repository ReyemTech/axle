//! `delivery.auto_merge`: the gate the GitHub poller runs before it merges a clean pull
//! request by itself (docs/superpowers/specs/2026-12-09-auto-merge-proven-reviews-design.md).
//!
//! `merge_gate` is pure and lists every `Blocker` that holds: Axle's own rules (proven review
//! rounds, CI, threads, the stack, the review cap, migrations, the project's class) **and**
//! GitHub's (`mergeStateStatus`, the merge methods the repository allows). Axle never
//! bypasses GitHub: a `BLOCKED` or `DIRTY` PR is reported with its reason and left to the
//! owner. `decide` turns the list into what to do now: merge, ask GitHub to update a branch
//! that is only behind (`delivery.update_branch`), turn GitHub's own auto-merge on while
//! required checks run (`delivery.native_auto_merge`), or wait.

use super::auto_complete::Verdict;
use crate::delivery::github::api::{RepoMergeSettings, Repository};
use crate::delivery::github::client::{MergeMethod, UpdateMethod};
use crate::delivery::github::review_sources::{ReviewProof, reviewers};
use crate::domain::{CiState, PrState, TaskPr};
use crate::settings::Effective;

/// GitHub's own view of whether the PR can merge, from the same GraphQL read as the review
/// state (`auto_complete::verdict`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeView {
    /// `mergeStateStatus`: `CLEAN`, `BLOCKED`, `BEHIND`, `UNSTABLE`, `DIRTY`, `HAS_HOOKS`,
    /// `DRAFT` or `UNKNOWN` (`None`: not said).
    pub merge_state: Option<String>,
    /// `reviewDecision`: `APPROVED`, `CHANGES_REQUESTED` or `REVIEW_REQUIRED`.
    pub review_decision: Option<String>,
    pub title: String,
    /// The changed paths; `None` when they did not fit one read (100).
    pub paths: Option<Vec<String>>,
    /// Lines added plus deleted, when GitHub said.
    pub lines: Option<i64>,
    /// Whether the base branch requires a merge queue (`None`: not known, on GHES).
    pub merge_queue: Option<bool>,
    pub repo: RepoMergeSettings,
    pub base_sha: Option<String>,
    /// The PR's GraphQL node id, for the branch-update and auto-merge mutations.
    pub node_id: Option<String>,
    /// GitHub's auto-merge is on for the PR now.
    pub native_enabled: bool,
    /// The base branch requires Axle's `axle/gate` status check (`None`: not known; the
    /// poller asks the rulesets).
    pub gate_required: Option<bool>,
}

/// The project's auto-merge settings, read together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatePolicy {
    /// `delivery.auto_merge`: `off`, `docs_test_ci`, `small` or `all`.
    pub scope: &'static str,
    /// `delivery.auto_merge_migrations`.
    pub migrations: bool,
    /// `review.min_rounds`.
    pub min_rounds: i64,
    /// `delivery.merge_method`: `auto`, `merge`, `squash` or `rebase`.
    pub merge_method: &'static str,
    /// `review.source`: `either`, `github` or `local`.
    pub source: &'static str,
    /// `delivery.auto_merge_max_lines`: the `small` class's limit.
    pub max_lines: i64,
    /// `delivery.update_branch`: `auto`, `rebase`, `merge` or `off`.
    pub update_branch: &'static str,
    /// `delivery.native_auto_merge`: `off` or `auto`.
    pub native: &'static str,
}

impl GatePolicy {
    pub fn from_settings(e: &Effective) -> Self {
        Self {
            scope: e.auto_merge(),
            migrations: e.auto_merge_migrations(),
            min_rounds: e.review_min_rounds(),
            merge_method: e.merge_method(),
            source: e.review_source(),
            max_lines: e.auto_merge_max_lines(),
            update_branch: e.update_branch(),
            native: e.native_auto_merge(),
        }
    }

    /// How a branch behind its base is updated (`None`: it is not). `auto` rebases: the
    /// project's rule is to rebase onto the base and never merge it in, which also suits a
    /// repository that requires linear history or allows no merge commits; `merge` only when
    /// chosen.
    pub fn update_method(&self) -> Option<UpdateMethod> {
        match self.update_branch {
            "off" => None,
            "merge" => Some(UpdateMethod::Merge),
            _ => Some(UpdateMethod::Rebase),
        }
    }

    /// Whether auto-merge is on at all.
    pub fn on(&self) -> bool {
        self.scope != "off"
    }
}

/// What the gate looks at for one PR.
#[derive(Debug, Clone)]
pub struct GateInput<'a> {
    /// The PR as stored (CI word, head, review marks).
    pub pr: &'a TaskPr,
    /// Its review state, read this cycle.
    pub verdict: &'a Verdict,
    /// The proofs that count for its head (`review_sources::effective`).
    pub proofs: &'a [ReviewProof],
    /// The PR below it in the stack has not merged yet: its number, when known.
    pub parent_unmerged: Option<Option<i64>>,
    /// What the owner and auto-merge itself recorded on the PR for its head.
    pub actions: PrActions,
}

/// What the owner and auto-merge itself recorded on one PR, as it bears on the current head
/// (`store::AutoMergeRow`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrActions {
    /// The owner paused auto-merge for the PR.
    pub paused: bool,
    /// Axle asked GitHub to update the branch at this head.
    pub update_asked: bool,
    /// Why that update failed.
    pub update_error: Option<String>,
    /// GitHub's own auto-merge was turned on at this head (and GitHub did not refuse).
    pub native_on: bool,
    /// Axle tried to turn GitHub's auto-merge on at this head (once per head; after a
    /// refusal Axle merges by itself).
    pub native_tried: bool,
    /// The head Axle turned GitHub's auto-merge on for and has not turned off since (any
    /// head: a later push leaves it on when a writer pushes).
    pub armed: Option<String>,
    /// GitHub refused Axle's merge token at this head, and why.
    pub denied: Option<String>,
}

impl PrActions {
    /// `row`'s actions as they bear on `head`.
    pub fn at(row: &crate::store::AutoMergeRow, head: &str) -> Self {
        let on = |h: &Option<String>| h.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(head));
        let update_asked = on(&row.update_head);
        Self {
            paused: row.paused,
            update_asked,
            update_error: row.update_error.clone().filter(|_| update_asked),
            native_on: on(&row.native_head) && row.native_error.is_none(),
            native_tried: on(&row.native_head),
            armed: row
                .native_head
                .clone()
                .filter(|_| row.native_error.is_none()),
            denied: row.denied.clone().filter(|_| on(&row.denied_head)),
        }
    }
}

/// One reason the poller did not auto-merge a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocker {
    /// `delivery.auto_merge` is `off`.
    Off,
    /// The PR is outside `docs_test_ci`.
    OutsideDocsTestCi,
    /// The PR is larger than the `small` class allows.
    TooLarge {
        lines: i64,
        max: i64,
    },
    /// GitHub did not say how many lines the PR changes.
    LinesUnknown,
    /// The owner paused auto-merge for this PR.
    Paused,
    /// GitHub refused Axle's merge token on this head: Axle stops trying it.
    TokenRights(String),
    NotOpen,
    Draft,
    /// The review state was read on another head than the stored one.
    StaleRead,
    Ci(CiState),
    TooFewReviews {
        have: usize,
        need: i64,
    },
    /// A qualifying reviewer's only review counted on the head has findings.
    UncleanReview {
        reviewer: String,
        head: String,
    },
    UnresolvedThreads(usize),
    /// More review threads than one read holds.
    ThreadsUnread,
    ChangesRequested,
    /// A review request on the head is not answered yet.
    RequestPending,
    ParentNotMerged(Option<i64>),
    ReviewCap,
    Migrations,
    /// The changed files did not fit one read.
    FilesUnknown,
    /// `delivery.merge_method` names a method the repository does not allow.
    MethodNotAllowed(&'static str),
    /// The repository allows no merge method.
    NoMethod,
    /// GitHub's `BLOCKED`, with why.
    GithubBlocked(&'static str),
    /// GitHub's `BLOCKED` by branch rules Axle cannot name (required checks still running,
    /// code owners, another rule).
    GithubRules,
    GithubDirty,
    /// GitHub's `BEHIND`; `updates`: `delivery.update_branch` is on.
    GithubBehind {
        updates: bool,
    },
    /// Axle asked GitHub to update the branch at this head and waits for the new head.
    Updating,
    /// The branch update Axle asked on this head failed.
    UpdateFailed(String),
    /// GitHub's own auto-merge is on for this head: GitHub merges it.
    NativeOn,
    /// GitHub's auto-merge would wait on the checks, but the base branch does not require
    /// `axle/gate`, so nothing would hold a later head: Axle merges directly instead.
    NativeNeedsGate,
    /// GitHub's auto-merge must be turned off, and GitHub did not (why).
    NativeStillOn(String),
    GithubUnstable,
    GithubDraft,
    GithubUnknown,
}

impl Blocker {
    /// One sentence for the task page and the poller's notes.
    pub fn reason(&self) -> String {
        match self {
            Self::Off => "Auto-merge is off for this project (delivery.auto_merge).".into(),
            Self::OutsideDocsTestCi => "Auto-merge takes only docs, tests and CI changes here, \
                                        and this PR changes other files."
                .into(),
            Self::TooLarge { lines, max } => format!(
                "The PR changes {lines} lines, more than the {max} auto-merge takes as a small \
                 change (delivery.auto_merge_max_lines)."
            ),
            Self::LinesUnknown => "GitHub did not say how many lines the PR changes, so Axle \
                                   cannot tell whether it is small."
                .into(),
            Self::Paused => "Auto-merge is paused for this PR; press Resume auto-merge to let \
                             Axle merge it."
                .into(),
            Self::TokenRights(why) => format!(
                "Axle's merge token can't merge here: {why}. Axle does not try this head again; \
                 merge it yourself or fix the token's rights and push."
            ),
            Self::NotOpen => "The PR is not open.".into(),
            Self::Draft => "The PR is a draft.".into(),
            Self::StaleRead => "The PR's head moved since its review state was read.".into(),
            Self::Ci(CiState::Failing) => "CI is failing.".into(),
            Self::Ci(CiState::Pending) => "CI is still running.".into(),
            Self::Ci(_) => "CI has not passed on the head.".into(),
            Self::TooFewReviews { have, need } => format!(
                "{have} of {need} required review{} on the head by a qualifying reviewer (a \
                 GitHub App, or an account with write access that did not write this PR).",
                if *need == 1 { "" } else { "s" }
            ),
            Self::UncleanReview { reviewer, head } => format!(
                "The review by {reviewer} on `{}` has findings, so it does not count.",
                &head[..head.len().min(12)]
            ),
            Self::UnresolvedThreads(n) => format!(
                "{n} unresolved review thread{}.",
                if *n == 1 { "" } else { "s" }
            ),
            Self::ThreadsUnread => "Not every review thread could be read.".into(),
            Self::ChangesRequested => "A reviewer requested changes.".into(),
            Self::RequestPending => "A review requested on the head has not answered yet.".into(),
            Self::ParentNotMerged(Some(n)) => {
                format!("The PR below it in the stack (#{n}) has not merged yet.")
            }
            Self::ParentNotMerged(None) => {
                "The PR below it in the stack has not merged yet.".into()
            }
            Self::ReviewCap => "The review rounds cap was reached (review.max_rounds); you \
                                decide."
                .into(),
            Self::Migrations => "The PR changes migrations/, which auto-merge leaves to you \
                                 (delivery.auto_merge_migrations)."
                .into(),
            Self::FilesUnknown => "The PR changes more files than one read holds, so Axle \
                                   cannot check them."
                .into(),
            Self::MethodNotAllowed(m) => format!(
                "The repository does not allow the {m} merge method (delivery.merge_method)."
            ),
            Self::NoMethod => "The repository allows no merge method Axle can use.".into(),
            Self::GithubBlocked(why) => format!("GitHub blocks the merge: {why}"),
            Self::GithubRules => "GitHub blocks the merge: branch rules hold it (required \
                                  checks, code owners or another rule); merge it on GitHub \
                                  once they pass."
                .into(),
            Self::GithubDirty => "GitHub: the PR has merge conflicts with its base.".into(),
            Self::GithubBehind { updates: true } => "GitHub: the PR is behind its base and the \
                                                     repository requires branches to be up to \
                                                     date; Axle updates it once nothing else \
                                                     blocks."
                .into(),
            Self::GithubBehind { updates: false } => "GitHub: the PR is behind its base and the \
                                                      repository requires branches to be up \
                                                      to date; branch updates are off \
                                                      (delivery.update_branch)."
                .into(),
            Self::Updating => "Axle asked GitHub to update the branch with its base; waiting \
                               for the new head."
                .into(),
            Self::UpdateFailed(why) => format!(
                "Axle could not update the branch with its base: {why}. The task's owner was \
                 told; Axle tries again after the next push."
            ),
            Self::NativeOn => "GitHub's auto-merge is on for this head: GitHub merges it once \
                               its required checks pass, including axle/gate, which Axle sets \
                               only on the head it checked."
                .into(),
            Self::NativeStillOn(why) => format!(
                "Axle could not turn off GitHub's auto-merge ({why}); axle/gate holds the \
                 merge, and Axle tries again on the next check."
            ),
            Self::NativeNeedsGate => "GitHub's auto-merge needs `axle/gate` as a required \
                                      check on the base branch; Axle merges directly instead \
                                      once the checks pass."
                .into(),
            Self::GithubUnstable => {
                "GitHub reports checks on the head that are not passing.".into()
            }
            Self::GithubDraft => "GitHub: the PR is a draft.".into(),
            Self::GithubUnknown => "GitHub has not finished working out whether the PR can \
                                    merge."
                .into(),
        }
    }
}

/// What to do about a PR now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoMergeDecision {
    Merge,
    /// Only GitHub's `BEHIND` holds it: ask GitHub to update the branch (once per head).
    UpdateBranch(UpdateMethod),
    /// Only required checks still running hold it, and the repository allows auto-merge:
    /// turn GitHub's own auto-merge on with this method (once per head).
    EnableNative(MergeMethod),
    Blocked(Vec<Blocker>),
    /// Only reviews are missing and the project wants Axle's local reviewer now
    /// (`review.source`). Acted on by the local reviewer (step 4 of the design); until
    /// then the PR waits like a blocked one.
    WaitForLocal,
}

/// The merge methods to try, in order, for `choice` (`delivery.merge_method`) on a
/// repository that allows `repo`: a fixed method alone (none when the repository says it is
/// off), or under `auto` the repository's default first, then merge commit, squash, rebase.
pub fn methods(repo: &Repository, choice: &str, default: Option<&str>) -> Vec<MergeMethod> {
    let allowed = MergeMethod::candidates(repo);
    let fixed = match choice {
        "merge" => Some(MergeMethod::Merge),
        "squash" => Some(MergeMethod::Squash),
        "rebase" => Some(MergeMethod::Rebase),
        _ => None,
    };
    if let Some(m) = fixed {
        return allowed.into_iter().filter(|a| *a == m).collect();
    }
    let first = match default.map(str::to_ascii_uppercase).as_deref() {
        Some("MERGE") => Some(MergeMethod::Merge),
        Some("SQUASH") => Some(MergeMethod::Squash),
        Some("REBASE") => Some(MergeMethod::Rebase),
        _ => None,
    };
    let mut out = allowed;
    if let Some(f) = first
        && let Some(i) = out.iter().position(|m| *m == f)
    {
        let m = out.remove(i);
        out.insert(0, m);
    }
    out
}

/// GraphQL's merge settings as the REST shape `MergeMethod::candidates` reads.
pub fn as_repository(s: &RepoMergeSettings) -> Repository {
    Repository {
        allow_merge_commit: s.merge_commit_allowed,
        allow_squash_merge: s.squash_merge_allowed,
        allow_rebase_merge: s.rebase_merge_allowed,
    }
}

/// Whether `path` is documentation, a test or CI configuration.
pub fn docs_test_ci_path(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    let name = p.rsplit('/').next().unwrap_or(&p);
    let docs = p.starts_with("docs/")
        || p.starts_with("doc/")
        || [".md", ".mdx", ".rst", ".adoc"]
            .iter()
            .any(|e| name.ends_with(e))
        || ["license", "notice", "authors"]
            .iter()
            .any(|n| name == *n || name.starts_with(&format!("{n}.")));
    let tests = p.starts_with("tests/")
        || p.starts_with("test/")
        || p.contains("/tests/")
        || p.contains("/test/")
        || p.contains("__tests__/")
        || ["_test.", ".test.", ".spec.", "_spec."]
            .iter()
            .any(|m| name.contains(m));
    let ci = p.starts_with(".github/")
        || p.starts_with(".circleci/")
        || p.starts_with(".buildkite/")
        || p.starts_with("ci/")
        || [
            ".gitlab-ci.yml",
            ".travis.yml",
            "jenkinsfile",
            "azure-pipelines.yml",
        ]
        .contains(&p.as_str());
    docs || tests || ci
}

/// Whether a conventional-commit `title` is a docs, test or CI change (`docs:`, `test:`,
/// `ci:`, `style:`, or `chore(ci|docs|test):`, any `!`).
pub fn docs_test_ci_title(title: &str) -> bool {
    let Some((head, _)) = title.split_once(':') else {
        return false;
    };
    let head = head.trim().trim_end_matches('!').to_ascii_lowercase();
    let (kind, scope) = match head.split_once('(') {
        Some((k, s)) => (k.trim().to_string(), Some(s.trim_end_matches(')').trim())),
        None => (head.clone(), None),
    };
    match kind.as_str() {
        "docs" | "test" | "tests" | "ci" | "style" => true,
        "chore" => scope.is_some_and(|s| matches!(s, "ci" | "docs" | "test" | "tests")),
        _ => false,
    }
}

/// Whether the PR (`view`) is inside `docs_test_ci`: every changed path is documentation, a
/// test or CI configuration. The paths decide, since a title can say anything; the title
/// decides only for a PR that changes no file. `None`: the paths are not known.
pub fn in_docs_test_ci(view: &MergeView) -> Option<bool> {
    let paths = view.paths.as_ref()?;
    Some(if paths.is_empty() {
        docs_test_ci_title(&view.title)
    } else {
        paths.iter().all(|p| docs_test_ci_path(p))
    })
}

fn touches_migrations(paths: &[String]) -> bool {
    paths
        .iter()
        .any(|p| p.starts_with("migrations/") || p.contains("/migrations/"))
}

/// Every reason the PR `input` may not auto-merge under `policy` (empty: it may).
pub fn merge_gate(policy: &GatePolicy, input: &GateInput<'_>) -> Vec<Blocker> {
    let mut out = Vec::new();
    let (pr, v) = (input.pr, input.verdict);
    let view = &v.github;
    match policy.scope {
        "off" => out.push(Blocker::Off),
        "docs_test_ci" if in_docs_test_ci(view) == Some(false) => {
            out.push(Blocker::OutsideDocsTestCi)
        }
        "small" => match view.lines {
            None => out.push(Blocker::LinesUnknown),
            Some(lines) if lines > policy.max_lines => out.push(Blocker::TooLarge {
                lines,
                max: policy.max_lines,
            }),
            Some(_) => {}
        },
        _ => {}
    }
    if input.actions.paused {
        out.push(Blocker::Paused);
    }
    if let Some(why) = &input.actions.denied {
        out.push(Blocker::TokenRights(why.clone()));
    }
    if pr.state != PrState::Open || !v.open {
        out.push(Blocker::NotOpen);
        return out;
    }
    if !pr
        .head_sha
        .as_deref()
        .is_some_and(|h| h.eq_ignore_ascii_case(&v.head_sha))
    {
        out.push(Blocker::StaleRead);
    }
    if v.draft {
        out.push(Blocker::Draft);
    }
    if pr.ci_state != CiState::Passing {
        out.push(Blocker::Ci(pr.ci_state));
    }
    let counted: Vec<ReviewProof> = match policy.source {
        // Local receipts come with the local reviewer (steps 3 to 5); GitHub's do not count.
        "local" => Vec::new(),
        _ => input.proofs.to_vec(),
    };
    // Only a clean proof counts: a review or receipt with findings proves no clean round.
    let (clean, unclean): (Vec<ReviewProof>, Vec<ReviewProof>) =
        counted.into_iter().partition(|p| p.clean);
    let clean_reviewers = reviewers(&clean);
    let have = clean_reviewers.len();
    if (have as i64) < policy.min_rounds {
        out.push(Blocker::TooFewReviews {
            have,
            need: policy.min_rounds,
        });
    }
    for reviewer in reviewers(&unclean) {
        if clean_reviewers.contains(&reviewer) {
            continue;
        }
        if let Some(p) = unclean.iter().find(|p| p.reviewer == reviewer) {
            out.push(Blocker::UncleanReview {
                reviewer,
                head: p.head_sha.clone(),
            });
        }
    }
    let marks = &pr.review_marks;
    let requested = marks
        .requested_head
        .as_deref()
        .is_some_and(|h| h.eq_ignore_ascii_case(&v.head_sha))
        && !v.codex_reviewed(&v.head_sha);
    if requested || v.request_pending {
        out.push(Blocker::RequestPending);
    }
    if !v.threads_complete {
        out.push(Blocker::ThreadsUnread);
    }
    let open = v.threads.iter().filter(|t| !t.resolved).count();
    if open > 0 {
        out.push(Blocker::UnresolvedThreads(open));
    }
    if v.changes_requested {
        out.push(Blocker::ChangesRequested);
    }
    if let Some(n) = input.parent_unmerged {
        out.push(Blocker::ParentNotMerged(n));
    }
    if marks.cap_reached || marks.cap_noted || v.cap_marker {
        out.push(Blocker::ReviewCap);
    }
    match &view.paths {
        None => out.push(Blocker::FilesUnknown),
        Some(paths) if !policy.migrations && touches_migrations(paths) => {
            out.push(Blocker::Migrations)
        }
        Some(_) => {}
    }
    let repo = as_repository(&view.repo);
    if methods(
        &repo,
        policy.merge_method,
        view.repo.viewer_default_merge_method.as_deref(),
    )
    .is_empty()
    {
        out.push(match policy.merge_method {
            "merge" => Blocker::MethodNotAllowed("merge commit"),
            "squash" => Blocker::MethodNotAllowed("squash"),
            "rebase" => Blocker::MethodNotAllowed("rebase"),
            _ => Blocker::NoMethod,
        });
    }
    match view.merge_state.as_deref() {
        Some("CLEAN" | "HAS_HOOKS") => {}
        Some("BLOCKED") => match view.review_decision.as_deref() {
            Some("REVIEW_REQUIRED") => out.push(Blocker::GithubBlocked(
                "branch protection requires an approving review (a comment is not an \
                 approval); approve it or merge it on GitHub.",
            )),
            Some("CHANGES_REQUESTED") => out.push(Blocker::GithubBlocked(
                "a reviewer requested changes, and branch protection holds the merge.",
            )),
            // A queue takes a PR its branch rules hold for the queue's own checks.
            _ if view.merge_queue == Some(true) => {}
            _ => out.push(Blocker::GithubRules),
        },
        Some("DIRTY") => out.push(Blocker::GithubDirty),
        Some("BEHIND") => out.push(match &input.actions {
            a if a.update_asked && a.update_error.is_some() => {
                Blocker::UpdateFailed(a.update_error.clone().unwrap_or_default())
            }
            a if a.update_asked => Blocker::Updating,
            _ => Blocker::GithubBehind {
                updates: policy.update_method().is_some(),
            },
        }),
        Some("UNSTABLE") => out.push(Blocker::GithubUnstable),
        Some("DRAFT") => out.push(Blocker::GithubDraft),
        _ => out.push(Blocker::GithubUnknown),
    }
    if input.actions.native_on {
        out.push(Blocker::NativeOn);
    }
    out
}

/// The merge method to turn GitHub's auto-merge on with, when `blockers` are only required
/// checks still running (Axle's CI word pending and GitHub's branch rules holding the merge),
/// the repository allows auto-merge, no merge queue takes the PR and
/// `delivery.native_auto_merge` is `auto`.
/// Whether GitHub's auto-merge may be turned on: `Arm` with the method, or `NeedsGate` when
/// it would be but the base branch does not require `axle/gate` (GitHub could then merge a
/// later head Axle never checked: a writer's push does not turn it off).
enum Native {
    Arm(MergeMethod),
    NeedsGate,
}

fn native_method(
    policy: &GatePolicy,
    input: &GateInput<'_>,
    blockers: &[Blocker],
) -> Option<Native> {
    let view = &input.verdict.github;
    let only_checks = blockers.contains(&Blocker::Ci(CiState::Pending))
        && blockers.contains(&Blocker::GithubRules)
        && blockers
            .iter()
            .all(|b| matches!(b, Blocker::Ci(CiState::Pending) | Blocker::GithubRules));
    if policy.native != "auto"
        || input.actions.native_tried
        || !only_checks
        || view.repo.auto_merge_allowed != Some(true)
        || view.merge_queue != Some(false)
    {
        return None;
    }
    let method = methods(
        &as_repository(&view.repo),
        policy.merge_method,
        view.repo.viewer_default_merge_method.as_deref(),
    )
    .into_iter()
    .next()?;
    Some(if view.gate_required == Some(true) {
        Native::Arm(method)
    } else {
        Native::NeedsGate
    })
}

/// Why GitHub's auto-merge, which Axle turned on (`actions.armed`) and GitHub still shows
/// on, must be turned off now: the head moved past the one Axle checked, or the gate no
/// longer passes for it but for the checks still running. `None`: leave it on.
pub fn disarm_reason(input: &GateInput<'_>, blockers: &[Blocker]) -> Option<String> {
    let armed = input.actions.armed.as_deref()?;
    if !input.verdict.github.native_enabled {
        return None;
    }
    if !armed.eq_ignore_ascii_case(&input.verdict.head_sha) {
        return Some("the head changed since Axle checked it".into());
    }
    blockers
        .iter()
        .find(|b| {
            !matches!(
                b,
                Blocker::Ci(CiState::Pending) | Blocker::GithubRules | Blocker::NativeOn
            )
        })
        .map(Blocker::reason)
}

/// Axle's `axle/gate` commit status for the head under `decision` (`blockers` from the
/// gate, `disarm` from `disarm_reason`): `success` only on the head the gate passed (to
/// merge, to turn GitHub's auto-merge on, or armed and still passing), `failure` when the
/// head moved or the PR is paused, `pending` with the first reason otherwise.
pub fn gate_status(
    decision: &AutoMergeDecision,
    input: &GateInput<'_>,
    blockers: &[Blocker],
    disarm: Option<&str>,
) -> (&'static str, String) {
    let passed = "Axle's auto-merge gate passed for this head.".to_string();
    match decision {
        AutoMergeDecision::Merge | AutoMergeDecision::EnableNative(_) => ("success", passed),
        _ if input.actions.native_on && disarm.is_none() => ("success", passed),
        _ if disarm.is_some() || input.actions.paused => (
            "failure",
            disarm
                .map(str::to_string)
                .unwrap_or_else(|| Blocker::Paused.reason()),
        ),
        _ => (
            "pending",
            blockers
                .first()
                .map(Blocker::reason)
                .unwrap_or_else(|| "Axle has not checked this head yet.".into()),
        ),
    }
}

/// What to do about the PR `input` under `policy`. `waited`: no GitHub review arrived within
/// `review.github_wait_minutes` (the local reviewer's turn under `review.source: either`).
pub fn decide(policy: &GatePolicy, input: &GateInput<'_>, waited: bool) -> AutoMergeDecision {
    let blockers = merge_gate(policy, input);
    if blockers.is_empty() {
        return AutoMergeDecision::Merge;
    }
    // Behind and nothing else: ask GitHub to bring the branch up to date.
    if let ([Blocker::GithubBehind { .. }], Some(m)) = (blockers.as_slice(), policy.update_method())
    {
        return AutoMergeDecision::UpdateBranch(m);
    }
    match native_method(policy, input, &blockers) {
        Some(Native::Arm(m)) => return AutoMergeDecision::EnableNative(m),
        Some(Native::NeedsGate) => {
            let mut blockers = blockers;
            blockers.push(Blocker::NativeNeedsGate);
            return AutoMergeDecision::Blocked(blockers);
        }
        None => {}
    }
    let only_reviews = blockers
        .iter()
        .all(|b| matches!(b, Blocker::TooFewReviews { .. }));
    if only_reviews && (policy.source == "local" || (policy.source == "either" && waited)) {
        return AutoMergeDecision::WaitForLocal;
    }
    AutoMergeDecision::Blocked(blockers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::github::review_sources::ProofSource;
    use crate::domain::{PrLinkedBy, ProjectId, ReviewState, TaskId};
    use crate::service::delivery::auto_complete::ThreadSeen;

    const HEAD: &str = "aa11bb22cc33dd44";

    fn pr() -> TaskPr {
        TaskPr {
            task_id: TaskId::new(),
            project_id: ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(12),
            url: "https://github.com/acme/web/pull/12".into(),
            linked_by: PrLinkedBy::Agent,
            head_ref: Some("feat/x".into()),
            base_ref: Some("main".into()),
            head_sha: Some(HEAD.into()),
            title: None,
            state: PrState::Open,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: CiState::Passing,
            ci_failing: Vec::new(),
            checked_at: None,
            mergeable: Some("clean".into()),
            review_state: ReviewState::Approved,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: 1,
            review_marks: Default::default(),
            linked_at: time::OffsetDateTime::UNIX_EPOCH,
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
        }
    }

    fn repo(merge: bool, squash: bool, rebase: bool, default: &str) -> RepoMergeSettings {
        RepoMergeSettings {
            merge_commit_allowed: Some(merge),
            squash_merge_allowed: Some(squash),
            rebase_merge_allowed: Some(rebase),
            auto_merge_allowed: Some(false),
            viewer_default_merge_method: Some(default.into()),
        }
    }

    /// A clean read: CLEAN on GitHub, a merge-only repository, docs changed.
    fn verdict() -> Verdict {
        Verdict {
            head_sha: HEAD.into(),
            open: true,
            threads_complete: true,
            threads: vec![ThreadSeen {
                resolved: true,
                outdated: false,
                opened_at: None,
            }],
            github: MergeView {
                merge_state: Some("CLEAN".into()),
                title: "docs: explain".into(),
                paths: Some(vec!["docs/delivery.md".into()]),
                repo: repo(true, false, false, "MERGE"),
                merge_queue: Some(false),
                ..MergeView::default()
            },
            ..Verdict::default()
        }
    }

    fn proof(who: &str) -> ReviewProof {
        ReviewProof {
            source: ProofSource::Review,
            reviewer: who.into(),
            head_sha: HEAD.into(),
            clean: true,
            at: None,
            url: None,
        }
    }

    fn policy(scope: &'static str) -> GatePolicy {
        GatePolicy {
            scope,
            migrations: false,
            min_rounds: 1,
            merge_method: "auto",
            source: "either",
            max_lines: 200,
            update_branch: "auto",
            native: "off",
        }
    }

    fn gate(p: &GatePolicy, pr: &TaskPr, v: &Verdict, proofs: &[ReviewProof]) -> Vec<Blocker> {
        merge_gate(
            p,
            &GateInput {
                pr,
                verdict: v,
                proofs,
                parent_unmerged: None,
                actions: PrActions::default(),
            },
        )
    }

    #[test]
    fn off_by_default_and_clean_merges_when_on() {
        let (pr, v, proofs) = (pr(), verdict(), [proof("coderabbitai")]);
        assert_eq!(gate(&policy("off"), &pr, &v, &proofs), [Blocker::Off]);
        assert!(gate(&policy("all"), &pr, &v, &proofs).is_empty());
        assert!(gate(&policy("docs_test_ci"), &pr, &v, &proofs).is_empty());
    }

    #[test]
    fn each_repo_merge_shape() {
        let pr = pr();
        let proofs = [proof("coderabbitai")];
        let p = policy("all");
        for (shape, settings) in [
            ("merge-only", repo(true, false, false, "MERGE")),
            ("squash-only", repo(false, true, false, "SQUASH")),
            ("rebase-only", repo(false, false, true, "REBASE")),
        ] {
            let mut v = verdict();
            v.github.repo = settings.clone();
            assert!(gate(&p, &pr, &v, &proofs).is_empty(), "{shape}");
            let only = methods(&as_repository(&settings), "auto", Some("MERGE"));
            assert_eq!(only.len(), 1, "{shape}: {only:?}");
        }
        // A fixed method the repository does not allow blocks; it never falls back.
        let mut v = verdict();
        v.github.repo = repo(false, true, false, "SQUASH");
        let fixed = GatePolicy {
            merge_method: "merge",
            ..policy("all")
        };
        assert_eq!(
            gate(&fixed, &pr, &v, &proofs),
            [Blocker::MethodNotAllowed("merge commit")]
        );
        // Auto puts the repository's default first.
        let all = repo(true, true, true, "SQUASH");
        assert_eq!(
            methods(&as_repository(&all), "auto", Some("SQUASH")),
            [MergeMethod::Squash, MergeMethod::Merge, MergeMethod::Rebase]
        );
        v.github.repo = repo(false, false, false, "MERGE");
        assert_eq!(gate(&p, &pr, &v, &proofs), [Blocker::NoMethod]);
    }

    #[test]
    fn a_merge_queue_takes_a_blocked_pr() {
        let (pr, proofs) = (pr(), [proof("coderabbitai")]);
        let mut v = verdict();
        v.github.merge_state = Some("BLOCKED".into());
        v.github.merge_queue = Some(true);
        assert!(gate(&policy("all"), &pr, &v, &proofs).is_empty());
        v.github.merge_queue = Some(false);
        assert_eq!(
            gate(&policy("all"), &pr, &v, &proofs),
            [Blocker::GithubRules]
        );
    }

    #[test]
    fn a_required_approval_blocks_with_its_reason() {
        let (pr, proofs) = (pr(), [proof("coderabbitai")]);
        let mut v = verdict();
        v.github.merge_state = Some("BLOCKED".into());
        v.github.review_decision = Some("REVIEW_REQUIRED".into());
        // Even with a queue: GitHub would refuse it.
        v.github.merge_queue = Some(true);
        let got = gate(&policy("all"), &pr, &v, &proofs);
        assert_eq!(got.len(), 1);
        assert!(got[0].reason().contains("approving review"), "{got:?}");
    }

    #[test]
    fn behind_dirty_unstable_and_unknown_each_block() {
        let (pr, proofs) = (pr(), [proof("coderabbitai")]);
        for (state, want) in [
            ("BEHIND", Blocker::GithubBehind { updates: true }),
            ("DIRTY", Blocker::GithubDirty),
            ("UNSTABLE", Blocker::GithubUnstable),
            ("UNKNOWN", Blocker::GithubUnknown),
            ("DRAFT", Blocker::GithubDraft),
        ] {
            let mut v = verdict();
            v.github.merge_state = Some(state.into());
            assert_eq!(gate(&policy("all"), &pr, &v, &proofs), [want]);
        }
        let mut v = verdict();
        v.github.merge_state = Some("HAS_HOOKS".into());
        assert!(gate(&policy("all"), &pr, &v, &proofs).is_empty());
    }

    #[test]
    fn a_stack_parent_must_merge_first() {
        // Merged by merge commit (the child is retargeted) or by squash (the child restacks
        // and its reviews carry over): either way the parent is merged and nothing blocks.
        let (pr, v, proofs) = (pr(), verdict(), [proof("coderabbitai")]);
        let input = |parent| GateInput {
            pr: &pr,
            verdict: &v,
            proofs: &proofs,
            parent_unmerged: parent,
            actions: PrActions::default(),
        };
        assert!(merge_gate(&policy("all"), &input(None)).is_empty());
        assert_eq!(
            merge_gate(&policy("all"), &input(Some(Some(11)))),
            [Blocker::ParentNotMerged(Some(11))]
        );
        assert!(Blocker::ParentNotMerged(Some(11)).reason().contains("#11"));
    }

    #[test]
    fn reviews_count_distinct_reviewers() {
        let (pr, v) = (pr(), verdict());
        let two = GatePolicy {
            min_rounds: 2,
            ..policy("all")
        };
        assert_eq!(
            gate(&two, &pr, &v, &[proof("a"), proof("a")]),
            [Blocker::TooFewReviews { have: 1, need: 2 }]
        );
        assert!(gate(&two, &pr, &v, &[proof("a"), proof("b")]).is_empty());
        assert_eq!(
            gate(&policy("all"), &pr, &v, &[]),
            [Blocker::TooFewReviews { have: 0, need: 1 }]
        );
    }

    #[test]
    fn only_clean_proofs_count() {
        let (pr, v) = (pr(), verdict());
        let dirty = |who: &str| ReviewProof {
            clean: false,
            ..proof(who)
        };
        let unclean = Blocker::UncleanReview {
            reviewer: "codex".into(),
            head: HEAD.into(),
        };
        assert_eq!(
            gate(&policy("all"), &pr, &v, &[dirty("codex")]),
            [Blocker::TooFewReviews { have: 0, need: 1 }, unclean.clone()]
        );
        assert!(unclean.reason().contains("codex"), "{}", unclean.reason());
        assert!(unclean.reason().contains("has findings"));
        // Another reviewer's clean proof meets the count; the findings still block.
        assert_eq!(
            gate(&policy("all"), &pr, &v, &[dirty("codex"), proof("b")]),
            [unclean]
        );
        // A clean proof by the same reviewer supersedes its proof with findings.
        assert!(gate(&policy("all"), &pr, &v, &[dirty("codex"), proof("codex")]).is_empty());
    }

    #[test]
    fn axle_rules_block() {
        let proofs = [proof("coderabbitai")];
        let p = policy("all");
        let mut red = pr();
        red.ci_state = CiState::Failing;
        assert_eq!(
            gate(&p, &red, &verdict(), &proofs),
            [Blocker::Ci(CiState::Failing)]
        );
        let mut v = verdict();
        v.threads[0].resolved = false;
        v.changes_requested = true;
        v.draft = true;
        assert_eq!(
            gate(&p, &pr(), &v, &proofs),
            [
                Blocker::Draft,
                Blocker::UnresolvedThreads(1),
                Blocker::ChangesRequested
            ]
        );
        let mut capped = pr();
        capped.review_marks.cap_reached = true;
        assert_eq!(gate(&p, &capped, &verdict(), &proofs), [Blocker::ReviewCap]);
        let mut moved = pr();
        moved.head_sha = Some("ffff0000".into());
        assert_eq!(gate(&p, &moved, &verdict(), &proofs), [Blocker::StaleRead]);
    }

    #[test]
    fn migrations_and_classes() {
        let (pr, proofs) = (pr(), [proof("coderabbitai")]);
        let mut v = verdict();
        v.github.paths = Some(vec!["migrations/sqlite/x.sql".into(), "src/a.rs".into()]);
        assert_eq!(
            gate(&policy("all"), &pr, &v, &proofs),
            [Blocker::Migrations]
        );
        let opted = GatePolicy {
            migrations: true,
            ..policy("all")
        };
        assert!(gate(&opted, &pr, &v, &proofs).is_empty());
        assert_eq!(
            gate(&policy("docs_test_ci"), &pr, &v, &proofs),
            [Blocker::OutsideDocsTestCi, Blocker::Migrations]
        );
        v.github.paths = None;
        assert_eq!(
            gate(&policy("all"), &pr, &v, &proofs),
            [Blocker::FilesUnknown]
        );
        let mut v = verdict();
        v.github.paths = Some(vec![
            "tests/ui/board.rs".into(),
            ".github/workflows/ci.yml".into(),
            "README.md".into(),
            "web/src/app.test.ts".into(),
        ]);
        assert!(gate(&policy("docs_test_ci"), &pr, &v, &proofs).is_empty());
    }

    #[test]
    fn small_counts_added_plus_deleted_lines() {
        let (pr, proofs) = (pr(), [proof("coderabbitai")]);
        let mut v = verdict();
        v.github.paths = Some(vec!["src/a.rs".into()]);
        v.github.lines = Some(200);
        assert!(gate(&policy("small"), &pr, &v, &proofs).is_empty());
        v.github.lines = Some(201);
        let got = gate(&policy("small"), &pr, &v, &proofs);
        assert_eq!(
            got,
            [Blocker::TooLarge {
                lines: 201,
                max: 200
            }]
        );
        assert!(got[0].reason().contains("201 lines"), "{got:?}");
        let tight = GatePolicy {
            max_lines: 10,
            ..policy("small")
        };
        v.github.lines = Some(11);
        assert_eq!(
            gate(&tight, &pr, &v, &proofs),
            [Blocker::TooLarge { lines: 11, max: 10 }]
        );
        v.github.lines = None;
        assert_eq!(
            gate(&policy("small"), &pr, &v, &proofs),
            [Blocker::LinesUnknown]
        );
        // `all` does not care about size.
        assert!(gate(&policy("all"), &pr, &v, &proofs).is_empty());
    }

    fn input_with<'a>(
        pr: &'a TaskPr,
        v: &'a Verdict,
        proofs: &'a [ReviewProof],
        actions: PrActions,
    ) -> GateInput<'a> {
        GateInput {
            pr,
            verdict: v,
            proofs,
            parent_unmerged: None,
            actions,
        }
    }

    #[test]
    fn paused_and_token_refusals_block() {
        let (pr, v, proofs) = (pr(), verdict(), [proof("coderabbitai")]);
        let paused = PrActions {
            paused: true,
            ..PrActions::default()
        };
        let got = merge_gate(&policy("all"), &input_with(&pr, &v, &proofs, paused));
        assert_eq!(got, [Blocker::Paused]);
        assert!(got[0].reason().contains("Resume auto-merge"));
        let denied = PrActions {
            denied: Some("GitHub answered 403 (forbidden)".into()),
            ..PrActions::default()
        };
        let got = merge_gate(&policy("all"), &input_with(&pr, &v, &proofs, denied));
        assert_eq!(got.len(), 1);
        assert!(
            got[0]
                .reason()
                .starts_with("Axle's merge token can't merge here: GitHub answered 403"),
            "{got:?}"
        );
    }

    #[test]
    fn a_pr_only_behind_gets_its_branch_updated_once() {
        let (pr, proofs) = (pr(), [proof("coderabbitai")]);
        let mut v = verdict();
        v.github.merge_state = Some("BEHIND".into());
        let input = input_with(&pr, &v, &proofs, PrActions::default());
        // `auto` rebases (the project's rule), in any repository shape.
        assert_eq!(
            decide(&policy("all"), &input, false),
            AutoMergeDecision::UpdateBranch(UpdateMethod::Rebase)
        );
        let merge = GatePolicy {
            update_branch: "merge",
            ..policy("all")
        };
        assert_eq!(
            decide(&merge, &input, false),
            AutoMergeDecision::UpdateBranch(UpdateMethod::Merge)
        );
        let off = GatePolicy {
            update_branch: "off",
            ..policy("all")
        };
        let got = merge_gate(&off, &input);
        assert_eq!(got, [Blocker::GithubBehind { updates: false }]);
        assert!(got[0].reason().contains("delivery.update_branch"));
        assert!(matches!(
            decide(&off, &input, false),
            AutoMergeDecision::Blocked(_)
        ));
        // Behind and red: nothing is updated yet.
        let mut red = pr.clone();
        red.ci_state = CiState::Failing;
        assert!(matches!(
            decide(
                &policy("all"),
                &input_with(&red, &v, &proofs, PrActions::default()),
                false
            ),
            AutoMergeDecision::Blocked(_)
        ));
        // Asked on this head: wait for the new head; failed: say why, never again.
        let asked = PrActions {
            update_asked: true,
            ..PrActions::default()
        };
        assert_eq!(
            merge_gate(&policy("all"), &input_with(&pr, &v, &proofs, asked)),
            [Blocker::Updating]
        );
        let failed = PrActions {
            update_asked: true,
            update_error: Some("the branch conflicts with its base".into()),
            ..PrActions::default()
        };
        let input = input_with(&pr, &v, &proofs, failed);
        assert!(matches!(
            merge_gate(&policy("all"), &input).as_slice(),
            [Blocker::UpdateFailed(_)]
        ));
        assert!(matches!(
            decide(&policy("all"), &input, false),
            AutoMergeDecision::Blocked(_)
        ));
    }

    #[test]
    fn native_auto_merge_only_while_required_checks_run() {
        let proofs = [proof("coderabbitai")];
        let mut pending = pr();
        pending.ci_state = CiState::Pending;
        let mut v = verdict();
        v.github.merge_state = Some("BLOCKED".into());
        v.github.repo = repo(false, true, false, "SQUASH");
        v.github.repo.auto_merge_allowed = Some(true);
        let native = GatePolicy {
            native: "auto",
            ..policy("all")
        };
        // Without `axle/gate` required on the base, never armed: Axle merges directly.
        let input = input_with(&pending, &v, &proofs, PrActions::default());
        match decide(&native, &input, false) {
            AutoMergeDecision::Blocked(b) => assert!(b.contains(&Blocker::NativeNeedsGate)),
            other => panic!("{other:?}"),
        }
        v.github.gate_required = Some(true);
        let input = input_with(&pending, &v, &proofs, PrActions::default());
        assert_eq!(
            decide(&native, &input, false),
            AutoMergeDecision::EnableNative(MergeMethod::Squash)
        );
        // Off by default.
        assert!(matches!(
            decide(&policy("all"), &input, false),
            AutoMergeDecision::Blocked(_)
        ));
        // Not when the repository does not allow it, nor with a merge queue.
        let mut no = v.clone();
        no.github.repo.auto_merge_allowed = Some(false);
        assert!(matches!(
            decide(
                &native,
                &input_with(&pending, &no, &proofs, PrActions::default()),
                false
            ),
            AutoMergeDecision::Blocked(_)
        ));
        let mut queued = v.clone();
        queued.github.merge_queue = None;
        assert!(matches!(
            decide(
                &native,
                &input_with(&pending, &queued, &proofs, PrActions::default()),
                false
            ),
            AutoMergeDecision::Blocked(_)
        ));
        // Not when anything else is missing (a review, here).
        assert!(matches!(
            decide(
                &native,
                &input_with(&pending, &v, &[], PrActions::default()),
                false
            ),
            AutoMergeDecision::Blocked(_)
        ));
        // Not when GitHub would merge at once (CLEAN while Axle's CI still runs).
        let mut clean = v.clone();
        clean.github.merge_state = Some("CLEAN".into());
        assert!(matches!(
            decide(
                &native,
                &input_with(&pending, &clean, &proofs, PrActions::default()),
                false
            ),
            AutoMergeDecision::Blocked(_)
        ));
        // Once on for the head: GitHub merges it, Axle does not.
        let on = PrActions {
            native_on: true,
            native_tried: true,
            ..PrActions::default()
        };
        let input = input_with(&pending, &v, &proofs, on.clone());
        assert!(merge_gate(&native, &input).contains(&Blocker::NativeOn));
        assert!(matches!(
            decide(&native, &input, false),
            AutoMergeDecision::Blocked(_)
        ));
        assert!(matches!(
            decide(&native, &input_with(&pr(), &v, &proofs, on), false),
            AutoMergeDecision::Blocked(_)
        ));
    }

    #[test]
    fn armed_auto_merge_is_disarmed_when_the_head_or_gate_moves() {
        let proofs = [proof("coderabbitai")];
        let mut pending = pr();
        pending.ci_state = CiState::Pending;
        let mut v = verdict();
        v.github.merge_state = Some("BLOCKED".into());
        v.github.native_enabled = true;
        let armed = |head: &str| PrActions {
            native_on: head == HEAD,
            native_tried: head == HEAD,
            armed: Some(head.into()),
            ..PrActions::default()
        };
        let p = GatePolicy {
            native: "auto",
            ..policy("all")
        };
        // Armed on this head, only checks running: left on, `axle/gate` success.
        let input = input_with(&pending, &v, &proofs, armed(HEAD));
        let blockers = merge_gate(&p, &input);
        assert_eq!(disarm_reason(&input, &blockers), None);
        let d = decide(&p, &input, false);
        assert_eq!(gate_status(&d, &input, &blockers, None).0, "success");
        // Armed on an older head: turned off, `axle/gate` failure on the new head.
        let input = input_with(&pending, &v, &proofs, armed("0ld0ld"));
        let blockers = merge_gate(&p, &input);
        let why = disarm_reason(&input, &blockers).expect("disarm");
        assert!(why.contains("head changed"));
        let d = decide(&p, &input, false);
        assert_eq!(gate_status(&d, &input, &blockers, Some(&why)).0, "failure");
        // Same head, but the gate no longer passes (a change request): turned off.
        let mut asked = v.clone();
        asked.changes_requested = true;
        let input = input_with(&pending, &asked, &proofs, armed(HEAD));
        let blockers = merge_gate(&p, &input);
        assert!(disarm_reason(&input, &blockers).is_some());
        // GitHub no longer shows it on: nothing to turn off.
        let mut off = v.clone();
        off.github.native_enabled = false;
        let input = input_with(&pending, &off, &proofs, armed("0ld0ld"));
        assert_eq!(disarm_reason(&input, &merge_gate(&p, &input)), None);
        // Paused: failure; anything else holding: pending.
        let paused = PrActions {
            paused: true,
            ..PrActions::default()
        };
        let input = input_with(&pending, &off, &proofs, paused);
        let blockers = merge_gate(&p, &input);
        let d = decide(&p, &input, false);
        assert_eq!(gate_status(&d, &input, &blockers, None).0, "failure");
        let input = input_with(&pending, &off, &[], PrActions::default());
        let blockers = merge_gate(&p, &input);
        let d = decide(&p, &input, false);
        assert_eq!(gate_status(&d, &input, &blockers, None).0, "pending");
    }

    #[test]
    fn actions_bear_on_their_own_head_only() {
        let row = crate::store::AutoMergeRow {
            url: "u".into(),
            number: Some(12),
            attempted_head: None,
            blockers: None,
            paused: true,
            update_head: Some("OLD1".into()),
            update_error: Some("conflict".into()),
            native_head: Some(HEAD.into()),
            native_error: None,
            denied_head: Some("old1".into()),
            denied: Some("403".into()),
            receipts: None,
        };
        let at = PrActions::at(&row, HEAD);
        assert_eq!(
            at,
            PrActions {
                paused: true,
                native_on: true,
                native_tried: true,
                armed: Some(HEAD.into()),
                ..PrActions::default()
            }
        );
        let refused = crate::store::AutoMergeRow {
            native_error: Some("refused".into()),
            ..row.clone()
        };
        let at = PrActions::at(&refused, HEAD);
        assert!(at.native_tried && !at.native_on);
        let old = PrActions::at(&row, "old1");
        assert!(old.update_asked && old.update_error.is_some() && old.denied.is_some());
    }

    #[test]
    fn conventional_titles() {
        for t in [
            "docs: x",
            "test(store): y",
            "ci!: z",
            "chore(ci): bump",
            "style: fmt",
        ] {
            assert!(docs_test_ci_title(t), "{t}");
        }
        for t in [
            "feat: x",
            "fix(docs): y",
            "chore(deps): z",
            "docs without colon",
        ] {
            assert!(!docs_test_ci_title(t), "{t}");
        }
        let view = MergeView {
            title: "docs: nothing changed".into(),
            paths: Some(vec![]),
            ..MergeView::default()
        };
        assert_eq!(in_docs_test_ci(&view), Some(true));
    }

    #[test]
    fn wait_for_local_only_when_reviews_alone_are_missing() {
        let (pr, v) = (pr(), verdict());
        let input = GateInput {
            pr: &pr,
            verdict: &v,
            proofs: &[],
            parent_unmerged: None,
            actions: PrActions::default(),
        };
        let local = GatePolicy {
            source: "local",
            ..policy("all")
        };
        assert_eq!(
            decide(&local, &input, false),
            AutoMergeDecision::WaitForLocal
        );
        assert!(matches!(
            decide(&policy("all"), &input, false),
            AutoMergeDecision::Blocked(_)
        ));
        assert_eq!(
            decide(&policy("all"), &input, true),
            AutoMergeDecision::WaitForLocal
        );
        let github = GatePolicy {
            source: "github",
            ..policy("all")
        };
        assert!(matches!(
            decide(&github, &input, true),
            AutoMergeDecision::Blocked(_)
        ));
        // A GitHub review does not count under `local`.
        let proofs = [proof("coderabbitai")];
        let input = GateInput {
            proofs: &proofs,
            ..input
        };
        assert_eq!(
            decide(&local, &input, false),
            AutoMergeDecision::WaitForLocal
        );
        assert_eq!(
            decide(&policy("all"), &input, false),
            AutoMergeDecision::Merge
        );
    }
}
