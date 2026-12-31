//! The local reviewer fallback: review jobs a reviewer worker claims under a lease, and the
//! append-only receipts it posts (see `Store::enqueue_review_job` and neighbours).
//!
//! A job names one PR head. `exclude_agent` is the agent that did the work (the task's
//! claimer): `claim_review_job` refuses that agent, the agent it was merged into, and every
//! token a session of either uses, so the author never reviews its own change. A receipt is
//! accepted only for a leased job whose lease token matches; its head, base, task and
//! reviewer are copied from the job and its `token_id` is the job's lease holder.

use std::fmt;
use std::str::FromStr;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{AgentId, TaskId, TokenId};

// In `shared` so the thin `axl reviewer` (no `server` feature) can bound its skip list by it.
pub use crate::shared::review::REVIEW_JOB_MAX_AGE;

/// Which reviewer a job asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewerKind {
    Codex,
    Claude,
}

impl ReviewerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }
}

impl fmt::Display for ReviewerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReviewerKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "codex" => Ok(Self::Codex),
            "claude" => Ok(Self::Claude),
            other => Err(format!("unknown reviewer {other:?}")),
        }
    }
}

/// Where a review job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewJobState {
    /// Waiting for a reviewer.
    Queued,
    /// A reviewer holds it until `lease_until`; after that another may take it over.
    Leased,
    Done,
    Failed,
    /// A newer head replaced it before it finished.
    Cancelled,
}

impl ReviewJobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Leased => "leased",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Queued or leased: the one job its head may have.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Leased)
    }
}

impl fmt::Display for ReviewJobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReviewJobState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "leased" => Ok(Self::Leased),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(format!("unknown review job state {other:?}")),
        }
    }
}

/// How a reviewer ends the job it holds (`Store::finish_review_job`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewJobEnd {
    Done,
    Failed,
}

impl ReviewJobEnd {
    pub fn state(self) -> ReviewJobState {
        match self {
            Self::Done => ReviewJobState::Done,
            Self::Failed => ReviewJobState::Failed,
        }
    }
}

/// A review job to queue (`Store::enqueue_review_job`).
#[derive(Debug, Clone)]
pub struct NewReviewJob<'a> {
    /// The new job's id; unused when the head already has an active job.
    pub id: Uuid,
    pub task_id: TaskId,
    /// `owner/name`.
    pub repo: &'a str,
    pub number: i64,
    pub head_sha: &'a str,
    pub base_sha: &'a str,
    pub base_ref: &'a str,
    pub reviewer: ReviewerKind,
    /// The author's agent. `None` takes the task's claimer (`tasks.owner_agent_id`) at
    /// enqueue time; still `None` (an unclaimed task) excludes nobody.
    pub exclude_agent: Option<AgentId>,
    pub now: OffsetDateTime,
}

/// A stored review job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewJob {
    pub id: Uuid,
    pub task_id: TaskId,
    pub repo: String,
    pub number: i64,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref: String,
    pub reviewer: ReviewerKind,
    pub exclude_agent: Option<AgentId>,
    pub state: ReviewJobState,
    /// The current (or last) lease's secret; a reviewer proves it holds the job with it.
    pub lease_token: Option<Uuid>,
    /// The token that holds (or last held) the lease.
    pub lease_holder: Option<TokenId>,
    pub lease_until: Option<OffsetDateTime>,
    /// How many times it was claimed.
    pub attempts: i32,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// Who asks for a review job (`Store::claim_review_job`): the bearer token, and the agent of
/// the calling session when there is one (a reviewer worker over `/v1` has none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewClaimer<'a> {
    pub token: TokenId,
    pub agent: Option<AgentId>,
    /// Only jobs that ask for this reviewer; `None` takes any.
    pub reviewer: Option<ReviewerKind>,
    /// Jobs never to hand out (ones this worker already tried), so a job it cannot run
    /// does not come back to it ahead of the rest of the queue.
    pub skip: &'a [Uuid],
    /// Only jobs after this one in claim order (`created_at`, then id): a worker whose skip
    /// list is full moves on past the jobs it already tried instead of cycling back.
    pub after: Option<Uuid>,
}

/// A receipt to record (`Store::insert_review_receipt`). Head, base, task, reviewer and
/// token come from the job.
#[derive(Debug, Clone)]
pub struct NewReviewReceipt<'a> {
    pub id: Uuid,
    pub job_id: Uuid,
    /// The job's current lease token: a receipt from a lapsed or foreign lease is refused.
    pub lease_token: Uuid,
    pub reviewer_version: &'a str,
    /// The machine that ran the review.
    pub host: &'a str,
    /// The findings, a JSON document.
    pub findings: &'a str,
    /// The worst finding's severity (`P0`…`P3`), `None` when there is none.
    pub max_severity: Option<&'a str>,
    /// No blocking finding.
    pub clean: bool,
    pub now: OffsetDateTime,
}

/// A stored receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewReceipt {
    pub id: Uuid,
    pub job_id: Uuid,
    pub task_id: TaskId,
    pub repo: String,
    pub number: i64,
    pub head_sha: String,
    pub base_sha: String,
    pub reviewer: ReviewerKind,
    pub reviewer_version: String,
    pub token_id: TokenId,
    pub host: String,
    /// JSON text, as stored (Postgres normalises `jsonb`).
    pub findings: String,
    pub max_severity: Option<String>,
    pub clean: bool,
    pub created_at: OffsetDateTime,
}
