//! The GitHub source in the UI: the PR chips' CI, merge and stall words, the source health
//! banner, and the task page's review status line and open findings. Every chip is labelled
//! text (no glyph or colour alone); GitHub's text is rendered as text.

use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use time::OffsetDateTime;

use super::views::{PrChip, StackStall, UiResult};
use super::views::{ago, html};
use crate::delivery::engine::project::TOKEN_SCOPE;
use crate::delivery::github::client::hhmm;
use crate::domain::{
    CiState, DeliveryStage, FindingState, GithubHealth, HealthState, ProjectId, ReviewFinding,
    ReviewState, Severity, TaskPr,
};
use crate::http::AppState;
use crate::service::delivery::github::{Stall, stack_stall};
use crate::service::delivery::landing::{Landing, landing};
use crate::store::{Store, StoreResult};

pub use crate::service::delivery::readiness::snapshot_blockers;

/// Keep the UI aligned with `engine::decide::main_red::MAX_HOLD` (six hours). The engine
/// change is being delivered separately, so this branch cannot import that constant yet.
pub const MAIN_RED_HOLD: time::Duration = time::Duration::hours(6);

/// Whether an open PR's current failing CI is still held because the same failures remain
/// on main. Engine marks are scoped to a PR head; a cleared mark is never active. Missing
/// `active` is accepted for legacy marks until their six-hour expiry.
pub async fn main_red_hold_active(
    store: &dyn Store,
    project_key: &str,
    pr: &TaskPr,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    if pr.state != crate::domain::PrState::Open || pr.ci_state != CiState::Failing {
        return Ok(false);
    }
    let (Some(number), Some(head)) = (pr.number, pr.head_sha.as_deref()) else {
        return Ok(false);
    };
    let Some(host) = project_key.split('/').next().filter(|h| !h.is_empty()) else {
        return Ok(false);
    };
    let key = crate::store::PrKey {
        forge: "github".into(),
        host: host.into(),
        repo_path: pr.repo.to_ascii_lowercase(),
        number,
    };
    let marks = store.engine_marks(&key).await?;
    Ok(main_red_hold_in(&marks, head, now))
}

/// The PR key `main_red_hold_active` reads the marks of, when it reads any (an open PR
/// failing CI, with a number and a head).
pub(super) fn main_red_key(project_key: &str, pr: &TaskPr) -> Option<crate::store::PrKey> {
    if pr.state != crate::domain::PrState::Open || pr.ci_state != CiState::Failing {
        return None;
    }
    let number = pr.number?;
    pr.head_sha.as_deref()?;
    let host = project_key.split('/').next().filter(|h| !h.is_empty())?;
    Some(crate::store::PrKey {
        forge: "github".into(),
        host: host.into(),
        repo_path: pr.repo.to_ascii_lowercase(),
        number,
    })
}

/// Whether `marks` (the PR's engine marks) hold an active, unexpired main-red hold on
/// `head` at `now`: `main_red_hold_active` without the read.
pub(super) fn main_red_hold_in(
    marks: &[crate::store::EngineMark],
    head: &str,
    now: OffsetDateTime,
) -> bool {
    crate::delivery::engine::decide::main_red::held_on(marks, head).is_some_and(|mark| {
        let active = match mark.detail.get("active") {
            None => true,
            Some(serde_json::Value::Bool(active)) => *active,
            Some(_) => false,
        };
        if !active {
            return false;
        }

        if let Some(expires_at) = mark.detail.get("expires_at") {
            return expires_at
                .as_str()
                .and_then(|expires_at| {
                    OffsetDateTime::parse(
                        expires_at,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .ok()
                })
                .is_some_and(|expires_at| now < expires_at);
        }

        // Legacy marks predate expires_at and rely on their six-hour creation-time bound.
        let age = now - mark.created_at;
        age >= time::Duration::ZERO && age < MAIN_RED_HOLD
    })
}

/// The GitHub source's health as the UI words it.
pub struct SourceHealth {
    token_configured: bool,
    /// `AXL_GITHUB_MERGE_TOKEN` is set: Axle can post on PRs (review requests, the cap note).
    merge_configured: bool,
    rows: HashMap<String, GithubHealth>,
    /// Projects with enabled stages and the GitHub source on, with their repo.
    projects: HashMap<ProjectId, String>,
}

impl SourceHealth {
    pub async fn load(
        store: &dyn Store,
        token_configured: bool,
        merge_configured: bool,
    ) -> StoreResult<Self> {
        let rows = store
            .github_health()
            .await?
            .into_iter()
            .map(|h| (h.scope.clone(), h))
            .collect();
        let projects = store
            .list_project_delivery()
            .await?
            .into_iter()
            .filter(|d| !d.stages.is_empty() && d.github_enabled)
            .filter_map(|d| d.repo.map(|r| (d.project_id, r)))
            .collect();
        Ok(Self {
            token_configured,
            merge_configured,
            rows,
            projects,
        })
    }

    pub async fn of(state: &AppState) -> StoreResult<Self> {
        Self::load(
            &*state.store,
            state.github.is_some(),
            state.github.as_ref().is_some_and(|g| g.merge.is_some()),
        )
        .await
    }

    /// The read token's expiry as the engine last stored it (any replica's engine); none
    /// while no read token is configured or the engine finds it missing, so a removed token's
    /// expiry is not shown. With it, the credential it belongs to (the one expiring soonest
    /// when several read credentials are in use), when the engine recorded one.
    pub fn token_expires(&self) -> Option<(OffsetDateTime, Option<&str>)> {
        let row = self.rows.get(TOKEN_SCOPE)?;
        if !self.token_configured || row.state == HealthState::Missing {
            return None;
        }
        row.token_expires_at
            .map(|at| (at, row.token_expires_label.as_deref()))
    }

    /// Whether `project` delivers through the GitHub source (stages on, a repo set).
    pub fn uses_github(&self, project: ProjectId) -> bool {
        self.projects.contains_key(&project)
    }

    fn token_problem(&self) -> Option<&GithubHealth> {
        self.rows
            .get(TOKEN_SCOPE)
            .filter(|h| h.state != HealthState::Ok)
    }

    /// What stalls `project`'s GitHub stages, in a few words ("GitHub token rejected");
    /// `None` when its source is healthy or it does not use GitHub.
    pub fn problem(&self, project: ProjectId) -> Option<String> {
        self.projects.get(&project)?;
        if !self.token_configured {
            return Some("GitHub token missing".into());
        }
        if let Some(h) = self.token_problem() {
            return Some(short_words(h.state).into());
        }
        self.rows
            .get(&project.to_string())
            .filter(|h| h.state != HealthState::Ok)
            .map(|h| short_words(h.state).into())
    }

    /// The banner sentences: one per unhealthy scope used by a project with stages.
    pub fn banner(&self) -> Vec<String> {
        if self.projects.is_empty() {
            return Vec::new();
        }
        if !self.token_configured {
            return vec!["GitHub token missing — delivery stages are paused.".into()];
        }
        if let Some(h) = self.token_problem() {
            return vec![token_sentence(h)];
        }
        let mut repos: Vec<&String> = self
            .projects
            .iter()
            .filter(|(p, _)| {
                self.rows
                    .get(&p.to_string())
                    .is_some_and(|h| h.state == HealthState::NoAccess)
            })
            .map(|(_, r)| r)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        repos.sort();
        repos
            .into_iter()
            .map(|r| format!("GitHub: no access to {r} — its delivery stages are paused."))
            .collect()
    }

    /// The projects page's warning for `project` when Axle reads its GitHub repo but has no
    /// merge token to write there: review rounds are not requested by Axle, only asked of the
    /// agents. `None` when it does not use GitHub, or nothing reads it at all.
    pub fn no_writes(&self, project: ProjectId) -> Option<&'static str> {
        (self.projects.contains_key(&project) && self.token_configured && !self.merge_configured)
            .then_some(
                "No merge token (AXL_GITHUB_MERGE_TOKEN): Axle cannot post review requests for \
                 review rounds; each PR's agent is asked to, and Needs you lists the PRs waiting.",
            )
    }

    /// The projects page's health line for `project`, or `None` when it does not use GitHub.
    pub fn line(&self, project: ProjectId, now: OffsetDateTime) -> Option<String> {
        self.projects.get(&project)?;
        if let Some(p) = self.problem(project) {
            return Some(format!("GitHub: {}", p.trim_start_matches("GitHub ")));
        }
        let checked = self
            .rows
            .get(&project.to_string())
            .and_then(|h| h.last_ok_at)
            .or_else(|| self.rows.get(TOKEN_SCOPE).and_then(|h| h.last_ok_at));
        Some(match checked {
            Some(t) => format!("GitHub: ok, checked {}", ago(now, t)),
            None => "GitHub: not checked yet".into(),
        })
    }
}

fn short_words(state: HealthState) -> &'static str {
    match state {
        HealthState::Ok => "GitHub ok",
        HealthState::Missing => "GitHub token missing",
        HealthState::Rejected => "GitHub token rejected",
        HealthState::RateLimited => "GitHub rate limited",
        HealthState::NoAccess => "no access to the repository",
        HealthState::Unreachable => "GitHub unreachable",
    }
}

fn token_sentence(h: &GithubHealth) -> String {
    let tail = "— delivery stages are paused.";
    match h.state {
        HealthState::Rejected => format!("GitHub token rejected since {} {tail}", hhmm(h.since)),
        HealthState::Missing => format!("GitHub token missing {tail}"),
        HealthState::RateLimited => match h.until {
            Some(u) => format!("GitHub rate limited until {} {tail}", hhmm(u)),
            None => format!("GitHub rate limited {tail}"),
        },
        HealthState::Unreachable => {
            format!("GitHub unreachable since {} {tail}", hhmm(h.since))
        }
        HealthState::NoAccess | HealthState::Ok => String::new(),
    }
}

/// The CI chip: its word, its tone (`ok`, `danger`, `warn`, `quiet`) and the checks link.
pub struct CiChip {
    pub text: &'static str,
    pub tone: &'static str,
    pub href: String,
}

/// The PR chip of a card, with what GitHub said of it: its task's current PR (`current_pr`)
/// out of `stack`, the task's `task_prs` rows. `stage` is the task's furthest stage and
/// `known` the stack's `landing::lineage`. A stall reads the whole stack (`stack_stall`):
/// another PR of the stack that is stuck gets its own chip (`stack_stalled`).
pub fn pr_chip(
    stack: &[TaskPr],
    stage: Option<DeliveryStage>,
    now: OffsetDateTime,
    problem: Option<String>,
    known: &[TaskPr],
) -> Option<PrChip> {
    pr_chip_with_hold(stack, stage, now, problem, known, false)
}

/// `pr_chip` with the engine-derived state of a bounded main-red hold.
pub fn pr_chip_with_hold(
    stack: &[TaskPr],
    stage: Option<DeliveryStage>,
    now: OffsetDateTime,
    problem: Option<String>,
    known: &[TaskPr],
    held_main_red: bool,
) -> Option<PrChip> {
    let pr = crate::store::current_pr(stack)?;
    let number = pr.number?;
    let before_merge = stage.is_none_or(|s| s <= DeliveryStage::InPr);
    // Only once GitHub has been read: without the source, "no CI" would be a guess.
    let ci = (before_merge && pr.checked_at.is_some() && pr.state == crate::domain::PrState::Open)
        .then(|| {
            let (text, tone) = match pr.ci_state {
                CiState::Passing => ("CI passing", "ok"),
                CiState::Failing if held_main_red => ("held: main is red", "warn"),
                CiState::Failing => ("CI failing", "danger"),
                CiState::Pending => ("CI pending", "warn"),
                CiState::None => ("no CI", "quiet"),
            };
            CiChip {
                text,
                tone,
                href: format!("{}/checks", pr.url),
            }
        });
    let merged = pr
        .merged_at
        .filter(|_| stage.is_some_and(|s| s >= DeliveryStage::Merged))
        .map(|at| {
            let href = pr
                .merge_commit_sha
                .as_deref()
                .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|sha| format!("https://github.com/{}/commit/{sha}", pr.repo));
            (format!("merged {}", ago(now, at)), href)
        });
    let words = |s: Stall| match s {
        Stall::ClosedUnmerged => "PR closed unmerged".to_string(),
        Stall::ParentClosed { closed, .. } => format!("stack closed at #{closed}"),
        Stall::MergedInto(b) => format!("merged into {b}"),
    };
    let (stalled, stack_stalled) = match stack_stall(stack, stage, known) {
        Some((p, s)) if p.url == pr.url => (Some(words(s)), None),
        Some((p, s)) => (
            None,
            p.number.map(|n| StackStall {
                number: n,
                url: p.url.clone(),
                text: format!("PR #{n}: {}", words(s)),
            }),
        ),
        None => (None, None),
    };
    let follows = match landing(pr, known) {
        Landing::Follows { parent, .. } if stage.is_none_or(|s| s < DeliveryStage::Merged) => {
            Some(format!("follows #{parent}"))
        }
        _ => None,
    };
    Some(PrChip {
        number,
        url: pr.url.clone(),
        ci,
        merged,
        stalled,
        stack_stalled,
        follows,
        source: problem.filter(|_| stage.is_none_or(|s| s < DeliveryStage::Deployed)),
        queued: queue_words(pr).map(|(text, state)| {
            (
                text,
                format!(
                    "In the merge queue: {state}. GitHub merges it once the queue's checks pass"
                ),
            )
        }),
    })
}

/// "Queued #2" and the entry's state in words ("awaiting checks") while the open PR is in
/// its merge queue, as the delivery engine last read it (`TaskPr::merge_queue`).
pub fn queue_words(pr: &TaskPr) -> Option<(String, &'static str)> {
    let q = pr
        .merge_queue
        .as_ref()
        .filter(|_| pr.state == crate::domain::PrState::Open)?;
    let state = crate::delivery::engine::merge_queue::QueueState::from_word(&q.state);
    Some((format!("Queued #{}", q.position), state.label()))
}

/// The merged PRs among `prs` with the rows of their stack parents (`landing::lineage`); empty
/// when none of them is merged.
pub async fn merged_lineage(
    store: &dyn crate::store::Store,
    prs: &[TaskPr],
) -> crate::store::StoreResult<Vec<TaskPr>> {
    let merged: Vec<TaskPr> = prs
        .iter()
        .filter(|p| p.state == crate::domain::PrState::Merged)
        .cloned()
        .collect();
    if merged.is_empty() {
        return Ok(Vec::new());
    }
    crate::service::delivery::landing::lineage(store, &merged).await
}

/// The review work on the task page: where the open PR stands before merging.
pub struct ReviewStatus {
    pub url: String,
    /// "CI passing · mergeable · approved".
    pub line: String,
}

/// The status line of an open PR GitHub has read, with its review rounds against the
/// project's `review.max_rounds`; `None` otherwise.
pub fn review_status(pr: &TaskPr, max_rounds: i64) -> Option<ReviewStatus> {
    if pr.number.is_none() || pr.state != crate::domain::PrState::Open || pr.checked_at.is_none() {
        return None;
    }
    let ci = match pr.ci_state {
        CiState::Passing => "CI passing".to_string(),
        CiState::Failing if pr.ci_failing.is_empty() => "CI failing".to_string(),
        CiState::Failing => format!("CI failing ({})", pr.ci_failing.join(", ")),
        CiState::Pending => "CI pending".to_string(),
        CiState::None => "no CI".to_string(),
    };
    let merge = match pr.mergeable.as_deref() {
        Some("clean" | "has_hooks" | "unstable") => "mergeable",
        Some("dirty") => "merge conflicts",
        Some("blocked") => "merge blocked by branch rules",
        Some("behind") => "behind its base branch",
        Some("draft") => "draft",
        _ => "mergeability unknown",
    };
    let review = match pr.review_state {
        ReviewState::Approved => "approved",
        ReviewState::ChangesRequested => "changes requested",
        ReviewState::Commented => "reviewed, no decision",
        ReviewState::None => "no reviews yet",
    };
    let rounds = if max_rounds <= 0 {
        format!("{} review rounds", pr.review_rounds)
    } else if pr.review_rounds >= max_rounds && pr.review_marks.next_counted() {
        format!(
            "review cap reached ({} of {max_rounds} rounds)",
            pr.review_rounds
        )
    } else if pr.review_marks.ceiling_reached(max_rounds) {
        format!(
            "review re-check ceiling reached ({} reviews, {} of {max_rounds} counted rounds)",
            pr.review_marks.codex_commits.len(),
            pr.review_rounds
        )
    } else {
        format!("{} of {max_rounds} review rounds", pr.review_rounds)
    };
    Some(ReviewStatus {
        url: pr.url.clone(),
        line: format!("{ci} · {merge} · {review} · {rounds}"),
    })
}

/// One open review finding on the task page.
pub struct FindingRow {
    pub severity: &'static str,
    /// Third-party text, shown as peer text.
    pub title: String,
    pub author: String,
    /// `src/a.rs:12`, when known.
    pub place: Option<String>,
    pub url: Option<String>,
    /// It raises a resolved thread's finding again on unchanged lines
    /// (`Threads::re_raised`): listed under Not blocking, whatever its severity.
    pub re_raised: bool,
}

/// The review comment ids of `pr`'s threads that re-raise a resolved finding on unchanged
/// lines (`PrSnapshot::re_raised`), from the engine's stored snapshot of it and its marks.
/// Empty when there is none or they cannot be read: the mark is a label, and the engine
/// decides what blocks.
/// `host` is the engine's GitHub host (`github::github_host`).
pub async fn re_raised_comments(store: &dyn Store, host: &str, pr: &TaskPr) -> HashSet<i64> {
    use crate::delivery::engine::model::PrSnapshot;
    let Some(number) = pr.number else {
        return HashSet::new();
    };
    let key = crate::store::PrKey {
        forge: "github".into(),
        host: host.to_string(),
        repo_path: pr.repo.clone(),
        number,
    };
    let Ok(Some(stored)) = store.pr_snapshot(&key).await else {
        return HashSet::new();
    };
    let Ok(snap) = PrSnapshot::from_stored(&stored) else {
        return HashSet::new();
    };
    // The engine's marks prove which requests it posted (`PrSnapshot::re_raised`); read
    // only when a thread could be re-raised at all.
    if !snap.may_re_raise() {
        return HashSet::new();
    }
    let Ok(marks) = store.engine_marks(&key).await else {
        return HashSet::new();
    };
    snap.threads
        .items
        .iter()
        .filter(|t| snap.re_raised(t, &marks))
        .filter_map(|t| t.number)
        .collect()
}

/// The open review findings of a task's PR, split by `review.blocking_severity`.
pub struct Findings {
    /// The cutoff, e.g. `P2`.
    pub cutoff: &'static str,
    /// At the cutoff or more severe, most severe first.
    pub blocking: Vec<FindingRow>,
    pub other: Vec<FindingRow>,
    /// Findings answered in their thread or outdated.
    pub settled: usize,
}

/// `None` when the PR has no findings at all.
/// `re_raised`: the comment ids of re-raised findings (`re_raised_comments`), which do not
/// block on their own.
pub fn findings(
    found: &[ReviewFinding],
    cutoff: Severity,
    re_raised: &HashSet<i64>,
) -> Option<Findings> {
    if found.is_empty() {
        return None;
    }
    let mut open: Vec<&ReviewFinding> = found
        .iter()
        .filter(|f| f.state == FindingState::Open)
        .collect();
    open.sort_by_key(|f| (f.severity, f.comment_id));
    let row = |f: &ReviewFinding| FindingRow {
        severity: f.severity.as_str(),
        title: super::needs::peer_line(&f.title, 160),
        author: super::needs::peer_line(&f.author, 40),
        place: f.path.as_ref().map(|p| match f.line {
            Some(l) => format!("{}:{l}", super::needs::peer_line(p, 120)),
            None => super::needs::peer_line(p, 120),
        }),
        url: f
            .url
            .clone()
            .filter(|u| u.starts_with("https://github.com/")),
        re_raised: re_raised.contains(&f.comment_id),
    };
    let (blocking, other): (Vec<_>, Vec<_>) = open
        .into_iter()
        .partition(|f| f.severity.blocks(cutoff) && !re_raised.contains(&f.comment_id));
    Some(Findings {
        cutoff: cutoff.as_str(),
        blocking: blocking.into_iter().map(row).collect(),
        other: other.into_iter().map(row).collect(),
        settled: found
            .iter()
            .filter(|f| f.state != FindingState::Open)
            .count(),
    })
}

#[derive(Template)]
#[template(path = "_delivery_banner.html")]
struct BannerFragment {
    lines: Vec<String>,
}

/// `GET /ui/delivery/banner`: the source health banner (empty when all is well).
pub async fn banner(State(state): State<AppState>) -> UiResult<Response> {
    let lines = SourceHealth::of(&state).await?.banner();
    html(&BannerFragment { lines })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(id: i64, severity: Severity) -> ReviewFinding {
        let at = time::macros::datetime!(2026-12-09 10:00 UTC);
        ReviewFinding {
            task_id: crate::domain::TaskId::new(),
            repo: "acme/web".into(),
            number: 7,
            comment_id: id,
            severity,
            state: FindingState::Open,
            author: "codex".into(),
            title: format!("Finding {id}"),
            path: Some("src/a.rs".into()),
            line: Some(3),
            url: None,
            created_at: at,
            updated_at: at,
        }
    }

    use time::macros::datetime;

    fn health(configured: bool, state: HealthState) -> SourceHealth {
        let at = datetime!(2026-12-15 9:00 UTC);
        let row = GithubHealth {
            scope: TOKEN_SCOPE.into(),
            state,
            since: at,
            until: None,
            last_ok_at: None,
            token_expires_at: Some(at),
            token_expires_label: Some("App".into()),
        };
        SourceHealth {
            token_configured: configured,
            merge_configured: false,
            rows: HashMap::from([(TOKEN_SCOPE.to_string(), row)]),
            projects: HashMap::new(),
        }
    }

    #[test]
    fn a_re_raised_finding_is_listed_as_not_blocking() {
        let found = [finding(1, Severity::P1), finding(2, Severity::P1)];
        let f = findings(&found, Severity::P2, &HashSet::from([2])).unwrap();
        assert_eq!(f.blocking.len(), 1);
        assert!(!f.blocking[0].re_raised);
        assert_eq!(f.other.len(), 1);
        assert!(f.other[0].re_raised);
        assert_eq!(f.other[0].title, "Finding 2");
    }

    #[test]
    fn a_removed_tokens_expiry_is_not_shown() {
        assert!(health(true, HealthState::Ok).token_expires().is_some());
        assert!(
            health(true, HealthState::Rejected)
                .token_expires()
                .is_some()
        );
        assert!(health(false, HealthState::Ok).token_expires().is_none());
        assert!(health(true, HealthState::Missing).token_expires().is_none());
    }
}
