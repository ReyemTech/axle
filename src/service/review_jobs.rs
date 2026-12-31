//! The server half of the local reviewer: a worker claims a review job, renews its lease
//! while it runs, and posts a receipt (`/v1/review-jobs`). Jobs are queued by the delivery
//! engine (`delivery::engine::local_review`).
//!
//! A receipt is accepted only from the job's lease holder (its token and lease token) and
//! only while the PR's head is still the job's. Axle then stores it (append-only), ends the
//! job, sets the `axle/review` commit status on the head and posts the findings at or above
//! `review.blocking_severity` as one PR review, inline where they name a line. GitHub posts
//! are best effort: the receipt stands, and the reply says what was not posted.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::clock::Clock;
use crate::delivery::github::client::GithubClient;
use crate::domain::{AgentId, PrState, TaskId, TokenId};
use crate::shared::links::RepoRef;
use crate::store::{NewReviewReceipt, ReviewClaimer, ReviewJob, ReviewJobEnd, Store, StoreError};

/// How long a claim or renewal holds a job.
pub const LEASE: Duration = Duration::minutes(10);
/// The commit status context a receipt sets.
pub const STATUS_CONTEXT: &str = "axle/review";
/// Most findings one receipt may carry.
pub const MAX_FINDINGS: usize = 200;
const MAX_TITLE: usize = 300;
const MAX_BODY: usize = 8_000;
const MAX_TEXT: usize = 200;

pub use crate::shared::review::Finding;

/// `POST /v1/review-jobs/{id}/receipt`.
#[derive(Debug, Clone, Deserialize)]
pub struct ReceiptRequest {
    pub lease_token: Uuid,
    /// The reviewer and its version, e.g. `codex-cli 0.40.0`.
    pub reviewer_version: String,
    /// The machine that ran the review.
    pub host: String,
    #[serde(default)]
    pub findings: Vec<Finding>,
}

/// A claimed job, as the worker sees it.
#[derive(Debug, Clone, Serialize)]
pub struct ClaimedJob {
    pub id: Uuid,
    pub task_id: TaskId,
    pub repo: String,
    pub number: i64,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref: String,
    pub reviewer: String,
    pub attempts: i32,
    pub lease_token: Uuid,
    pub lease_until: Option<String>,
}

fn rfc3339(t: Option<OffsetDateTime>) -> Option<String> {
    t.and_then(|t| {
        t.format(&time::format_description::well_known::Rfc3339)
            .ok()
    })
}

impl ClaimedJob {
    fn of(j: ReviewJob) -> Option<Self> {
        Some(Self {
            lease_token: j.lease_token?,
            lease_until: rfc3339(j.lease_until),
            id: j.id,
            task_id: j.task_id,
            repo: j.repo,
            number: j.number,
            head_sha: j.head_sha,
            base_sha: j.base_sha,
            base_ref: j.base_ref,
            reviewer: j.reviewer.to_string(),
            attempts: j.attempts,
        })
    }
}

/// What a receipt did.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReceiptOutcome {
    pub receipt_id: Uuid,
    /// The job's repository (`owner/name`), for the caller.
    #[serde(skip)]
    pub repo: String,
    /// No finding at or above `review.blocking_severity`.
    pub clean: bool,
    pub max_severity: Option<String>,
    /// Findings at or above `review.blocking_severity`.
    pub blocking: usize,
    pub status_posted: bool,
    pub review_posted: bool,
    /// Why a GitHub post did not happen, when one did not.
    pub github_error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReviewJobError {
    #[error("no such review job")]
    NotFound,
    #[error("the review job is not leased to this token under that lease token")]
    NotHolder,
    #[error("the pull request moved past head {0}; the job was cancelled")]
    HeadMoved(String),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn check_receipt(r: &ReceiptRequest) -> Result<(), ReviewJobError> {
    let bad = |m: &str| Err(ReviewJobError::Invalid(m.into()));
    for (name, v) in [("reviewer_version", &r.reviewer_version), ("host", &r.host)] {
        if v.trim().is_empty() || v.chars().count() > MAX_TEXT {
            return bad(&format!("{name} must be 1 to {MAX_TEXT} characters"));
        }
    }
    if r.findings.len() > MAX_FINDINGS {
        return bad(&format!("at most {MAX_FINDINGS} findings"));
    }
    for f in &r.findings {
        if f.title.trim().is_empty() || f.title.chars().count() > MAX_TITLE {
            return bad(&format!(
                "a finding's title must be 1 to {MAX_TITLE} characters"
            ));
        }
        if f.body.chars().count() > MAX_BODY {
            return bad(&format!(
                "a finding's body may have at most {MAX_BODY} characters"
            ));
        }
        if let Some(p) = &f.path
            && (p.is_empty()
                || p.starts_with('/')
                || p.split('/').any(|s| s == "..")
                || p.chars().count() > 1_000)
        {
            return bad("a finding's path must be relative to the repository");
        }
    }
    Ok(())
}

/// The inline comment and body text of `f`.
fn finding_text(f: &Finding) -> String {
    if f.body.trim().is_empty() {
        format!("**{}** {}", f.severity, f.title.trim())
    } else {
        format!("**{}** {}\n\n{}", f.severity, f.title.trim(), f.body.trim())
    }
}

/// The review body and inline comments for `blocking` findings at `head`.
pub fn review_payload(
    reviewer: &str,
    host: &str,
    head: &str,
    blocking: &[&Finding],
) -> (String, Vec<serde_json::Value>) {
    let mut body = format!(
        "Local {reviewer} review on {host}, head `{}`: {} blocking finding(s).",
        &head[..head.len().min(12)],
        blocking.len()
    );
    let mut comments = Vec::new();
    for f in blocking {
        match (&f.path, f.line) {
            (Some(path), Some(line)) if line > 0 => comments.push(serde_json::json!({
                "path": path,
                "line": line,
                "side": "RIGHT",
                "body": finding_text(f),
            })),
            _ => {
                body.push_str("\n\n");
                if let Some(p) = &f.path {
                    body.push_str(&format!("`{p}`: "));
                }
                body.push_str(&finding_text(f));
            }
        }
    }
    (body, comments)
}

pub struct ReviewJobService {
    store: Arc<dyn Store>,
    clock: Arc<dyn Clock>,
    github: Option<Arc<GithubClient>>,
}

impl ReviewJobService {
    pub fn new(
        store: Arc<dyn Store>,
        clock: Arc<dyn Clock>,
        github: Option<Arc<GithubClient>>,
    ) -> Self {
        Self {
            store,
            clock,
            github,
        }
    }

    /// Leases the oldest job `token` may review (never its own agent's work), if any: only
    /// one asking for `reviewer` when given, none of `skip`, and only ones after `after`.
    pub async fn claim(
        &self,
        token: TokenId,
        agent: Option<AgentId>,
        reviewer: Option<crate::store::ReviewerKind>,
        skip: &[Uuid],
        after: Option<Uuid>,
    ) -> Result<Option<ClaimedJob>, ReviewJobError> {
        let job = self
            .store
            .claim_review_job(
                ReviewClaimer {
                    token,
                    agent,
                    reviewer,
                    skip,
                    after,
                },
                self.clock.now(),
                LEASE,
            )
            .await?;
        Ok(job.and_then(ClaimedJob::of))
    }

    /// The job, when `token` holds its lease under `lease_token`.
    async fn held(
        &self,
        token: TokenId,
        id: Uuid,
        lease_token: Uuid,
    ) -> Result<ReviewJob, ReviewJobError> {
        let job = self
            .store
            .review_job(id)
            .await?
            .ok_or(ReviewJobError::NotFound)?;
        // A lapsed lease is lost even before another worker takes the job over.
        if job.lease_holder != Some(token)
            || job.lease_token != Some(lease_token)
            || job.state != crate::store::ReviewJobState::Leased
            || job.lease_until.is_none_or(|u| u <= self.clock.now())
        {
            return Err(ReviewJobError::NotHolder);
        }
        Ok(job)
    }

    /// Extends the lease; the new end. `NotHolder` once it was finished, cancelled or taken
    /// over: the worker stops.
    pub async fn renew(
        &self,
        token: TokenId,
        id: Uuid,
        lease_token: Uuid,
    ) -> Result<Option<String>, ReviewJobError> {
        self.held(token, id, lease_token).await?;
        let now = self.clock.now();
        if !self
            .store
            .renew_review_job(id, lease_token, now, LEASE)
            .await?
        {
            return Err(ReviewJobError::NotHolder);
        }
        Ok(rfc3339(Some(now + LEASE)))
    }

    /// Releases a live claim immediately so another matching worker can take it.
    pub async fn release(
        &self,
        token: TokenId,
        id: Uuid,
        lease_token: Uuid,
    ) -> Result<(), ReviewJobError> {
        self.held(token, id, lease_token).await?;
        if !self
            .store
            .release_review_job(id, lease_token, self.clock.now())
            .await?
        {
            return Err(ReviewJobError::NotHolder);
        }
        Ok(())
    }

    /// Records a receipt (see the module doc).
    pub async fn receipt(
        &self,
        token: TokenId,
        id: Uuid,
        req: &ReceiptRequest,
    ) -> Result<ReceiptOutcome, ReviewJobError> {
        check_receipt(req)?;
        let job = self.held(token, id, req.lease_token).await?;
        let now = self.clock.now();
        // The head must still be the PR's, as Axle's PR row last saw it.
        let row = self
            .store
            .task_prs(&[job.task_id])
            .await?
            .into_iter()
            .find(|p| p.repo.eq_ignore_ascii_case(&job.repo) && p.number == Some(job.number));
        let current = row
            .as_ref()
            .filter(|p| p.state == PrState::Open)
            .and_then(|p| p.head_sha.clone());
        if !current
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(&job.head_sha))
        {
            match current.as_deref() {
                Some(h) => {
                    self.store
                        .cancel_review_jobs_for_older_heads(&job.repo, job.number, h, now)
                        .await?;
                }
                None => {
                    self.store
                        .finish_review_job(id, req.lease_token, ReviewJobEnd::Failed, now)
                        .await?;
                }
            }
            return Err(ReviewJobError::HeadMoved(job.head_sha));
        }
        let project = row.as_ref().map(|p| p.project_id);
        let cutoff = crate::service::settings::effective(&*self.store, project)
            .await?
            .blocking_severity();
        let blocking: Vec<&Finding> = req
            .findings
            .iter()
            .filter(|f| f.severity.blocks(cutoff))
            .collect();
        let max_severity = req.findings.iter().map(|f| f.severity).min();
        let clean = blocking.is_empty();
        let findings = serde_json::to_string(&req.findings)
            .map_err(|e| ReviewJobError::Invalid(e.to_string()))?;
        let max_word = max_severity.map(|s| s.as_str());
        let receipt = self
            .store
            .insert_review_receipt(&NewReviewReceipt {
                id: Uuid::now_v7(),
                job_id: id,
                lease_token: req.lease_token,
                reviewer_version: req.reviewer_version.trim(),
                host: req.host.trim(),
                findings: &findings,
                max_severity: max_word,
                clean,
                now,
            })
            .await?
            .ok_or(ReviewJobError::NotHolder)?;
        self.store
            .finish_review_job(id, req.lease_token, ReviewJobEnd::Done, now)
            .await?;
        let mut out = ReceiptOutcome {
            receipt_id: receipt.id,
            repo: job.repo.clone(),
            clean,
            max_severity: max_word.map(str::to_string),
            blocking: blocking.len(),
            status_posted: false,
            review_posted: false,
            github_error: None,
        };
        let (Some(github), Some(repo)) = (self.github.as_ref(), RepoRef::parse(&job.repo)) else {
            out.github_error = Some("no GitHub credential is configured".into());
            return Ok(out);
        };
        let reviewer = job.reviewer.as_str();
        let description = if clean {
            format!("Local {reviewer} review: no blocking findings")
        } else {
            format!(
                "Local {reviewer} review: {} blocking finding(s), worst {}",
                blocking.len(),
                max_word.unwrap_or("?")
            )
        };
        let state = if clean { "success" } else { "failure" };
        match github
            .set_commit_status(&repo, &job.head_sha, state, STATUS_CONTEXT, &description)
            .await
        {
            Ok(()) => out.status_posted = true,
            Err(e) => out.github_error = Some(format!("commit status: {e}")),
        }
        if !clean {
            let (body, comments) =
                review_payload(reviewer, req.host.trim(), &job.head_sha, &blocking);
            let mut posted = github
                .create_review(&repo, job.number, &job.head_sha, &body, &comments)
                .await;
            // A line outside the diff makes GitHub refuse the whole review (422): post every
            // finding in the body instead.
            if posted.is_err() && !comments.is_empty() {
                let unplaced: Vec<Finding> = blocking
                    .iter()
                    .map(|f| Finding {
                        line: None,
                        ..(*f).clone()
                    })
                    .collect();
                let refs: Vec<&Finding> = unplaced.iter().collect();
                let (body, _) = review_payload(reviewer, req.host.trim(), &job.head_sha, &refs);
                posted = github
                    .create_review(&repo, job.number, &job.head_sha, &body, &[])
                    .await;
            }
            match posted {
                Ok(()) => out.review_posted = true,
                Err(e) => {
                    let e = format!("review: {e}");
                    out.github_error = Some(match out.github_error.take() {
                        Some(prev) => format!("{prev}; {e}"),
                        None => e,
                    });
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Severity;

    fn finding(sev: Severity, path: Option<&str>, line: Option<u32>) -> Finding {
        Finding {
            severity: sev,
            title: "Off by one".into(),
            body: "The loop skips the last row.".into(),
            path: path.map(str::to_string),
            line,
        }
    }

    #[test]
    fn payload_places_findings_with_a_line_inline_and_the_rest_in_the_body() {
        let a = finding(Severity::P1, Some("src/a.rs"), Some(12));
        let b = finding(Severity::P2, Some("src/b.rs"), None);
        let (body, comments) = review_payload("codex", "mac", "abcdef1234567890", &[&a, &b]);
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["path"], "src/a.rs");
        assert_eq!(comments[0]["line"], 12);
        assert!(
            comments[0]["body"]
                .as_str()
                .unwrap()
                .starts_with("**P1** Off by one")
        );
        assert!(body.contains("head `abcdef123456`: 2 blocking finding(s)"));
        assert!(body.contains("`src/b.rs`: **P2** Off by one"));
    }

    #[test]
    fn receipts_with_bad_text_or_paths_are_refused() {
        let ok = ReceiptRequest {
            lease_token: Uuid::nil(),
            reviewer_version: "codex 1".into(),
            host: "mac".into(),
            findings: vec![finding(Severity::P2, Some("src/a.rs"), Some(1))],
        };
        assert!(check_receipt(&ok).is_ok());
        let mut bad = ok.clone();
        bad.host = " ".into();
        assert!(check_receipt(&bad).is_err());
        let mut bad = ok.clone();
        bad.findings[0].path = Some("../etc/passwd".into());
        assert!(check_receipt(&bad).is_err());
        let mut bad = ok;
        bad.findings[0].title = String::new();
        assert!(check_receipt(&bad).is_err());
    }
}
