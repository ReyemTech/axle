//! `delivery.auto_merge`: the gate the GitHub poller runs before it merges a clean pull
//! request by itself (docs/superpowers/specs/2026-12-09-auto-merge-proven-reviews-design.md).
//!
//! `merge_gate` is pure and lists every `Blocker` that holds: Axle's own rules (proven review
//! rounds, CI, threads, the stack, the review cap, migrations, the project's class) **and**
//! GitHub's (`mergeStateStatus`, the merge methods the repository allows). Axle never
//! bypasses GitHub: a `BLOCKED`, `DIRTY` or `BEHIND` PR is reported with its reason and left
//! to the owner. `decide` turns the list into what to do now.

use super::auto_complete::Verdict;
use crate::delivery::github::api::{RepoMergeSettings, Repository};
use crate::delivery::github::client::MergeMethod;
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
}

impl GatePolicy {
    pub fn from_settings(e: &Effective) -> Self {
        Self {
            scope: e.auto_merge(),
            migrations: e.auto_merge_migrations(),
            min_rounds: e.review_min_rounds(),
            merge_method: e.merge_method(),
            source: e.review_source(),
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
}

/// One reason the poller did not auto-merge a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocker {
    /// `delivery.auto_merge` is `off`.
    Off,
    /// The PR is outside `docs_test_ci`.
    OutsideDocsTestCi,
    /// `small` is not built yet (step 2 of the design).
    SmallNotYet,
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
    GithubDirty,
    GithubBehind,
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
            Self::SmallNotYet => "Auto-merge by size (small) is not available yet; merge it \
                                  yourself or choose another class."
                .into(),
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
            Self::GithubDirty => "GitHub: the PR has merge conflicts with its base.".into(),
            Self::GithubBehind => "GitHub: the PR is behind its base and the repository \
                                   requires branches to be up to date (Axle does not update \
                                   branches yet)."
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
        // TODO(AM 2/5): the `small` class (delivery.auto_merge_max_lines).
        "small" => out.push(Blocker::SmallNotYet),
        _ => {}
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
            _ => out.push(Blocker::GithubBlocked(
                "branch rules hold the merge (required checks, code owners or another rule); \
                 merge it on GitHub once they pass.",
            )),
        },
        Some("DIRTY") => out.push(Blocker::GithubDirty),
        Some("BEHIND") => out.push(Blocker::GithubBehind),
        Some("UNSTABLE") => out.push(Blocker::GithubUnstable),
        Some("DRAFT") => out.push(Blocker::GithubDraft),
        _ => out.push(Blocker::GithubUnknown),
    }
    out
}

/// What to do about the PR `input` under `policy`. `waited`: no GitHub review arrived within
/// `review.github_wait_minutes` (the local reviewer's turn under `review.source: either`).
pub fn decide(policy: &GatePolicy, input: &GateInput<'_>, waited: bool) -> AutoMergeDecision {
    let blockers = merge_gate(policy, input);
    if blockers.is_empty() {
        return AutoMergeDecision::Merge;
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
        }
    }

    fn policy(scope: &'static str) -> GatePolicy {
        GatePolicy {
            scope,
            migrations: false,
            min_rounds: 1,
            merge_method: "auto",
            source: "either",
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
        assert!(matches!(
            gate(&policy("all"), &pr, &v, &proofs).as_slice(),
            [Blocker::GithubBlocked(_)]
        ));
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
            ("BEHIND", Blocker::GithubBehind),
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
        assert_eq!(
            gate(&policy("small"), &pr, &v, &proofs),
            [Blocker::SmallNotYet]
        );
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
