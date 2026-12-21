//! Standing jobs: a named, long-lived job in a project (e.g. "Issue intake") with standing
//! instructions and an optional host/harness pin for the agent that does it. A job grants
//! no permissions; it only names who handles a kind of task. The name is unique per project.

use time::OffsetDateTime;

use crate::domain::{ProjectId, StandingJobId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingJob {
    pub id: StandingJobId,
    pub project_id: ProjectId,
    pub name: String,
    pub instructions: String,
    pub pin_host: Option<String>,
    pub pin_harness: Option<String>,
    pub close_issue_on_cancel: bool,
    pub enabled: bool,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// The editable fields of a job: what `create_standing_job` writes, and what
/// `update_standing_job` replaces (with `id` naming the job; ignored on create).
#[derive(Debug, Clone)]
pub struct StandingJobDraft<'a> {
    pub id: StandingJobId,
    pub project: ProjectId,
    pub name: &'a str,
    pub instructions: &'a str,
    pub pin_host: Option<&'a str>,
    pub pin_harness: Option<&'a str>,
    /// The task sources (source, host) of the job's project that route to it, written in
    /// the same transaction as the job (as `Store::set_standing_job_sources` does); `None`
    /// leaves its sources as they are.
    pub sources: Option<&'a [(String, String)]>,
    pub close_issue_on_cancel: bool,
    pub now: OffsetDateTime,
}

/// The outcome of creating or editing a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandingJobWrite {
    Saved(StandingJob),
    /// Another job of the project already has the name.
    NameTaken,
    /// The job to edit does not exist.
    NotFound,
}

/// The standing job a task came through (`tasks.standing_job_id`), with the job's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStandingJob {
    pub task_id: crate::domain::TaskId,
    pub job_id: StandingJobId,
    pub project_id: ProjectId,
    pub name: String,
}

/// One of a project's task source bindings and the job it routes to, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingJobSource {
    pub source: String,
    pub host: String,
    pub standing_job_id: Option<StandingJobId>,
}
