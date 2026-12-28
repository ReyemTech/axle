//! Neutral persistence values for task source bindings, references and outbound effects.
//! Source supplied text and JSON are opaque data at this layer.
use crate::domain::{ProjectId, StandingJobId, TaskId};
use time::Duration;
use time::OffsetDateTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalRefWrite(pub ExternalRef);

impl ExternalRefWrite {
    /// Insert once by scoped source identity. Existing refs are returned unchanged.
    pub fn identity(&self) -> (&str, &str, &str) {
        (&self.0.source, &self.0.host, &self.0.external_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalRefDraft {
    pub source: String,
    pub host: String,
    pub external_id: String,
    pub canonical_url: String,
    pub metadata_json: String,
    pub created_at: OffsetDateTime,
    /// The standing job the import routes the task to, written to the task's
    /// `standing_job_id` in the same transaction (not to the reference). Set by
    /// `TaskSourceService::import` from the binding; adapters leave it `None`.
    pub standing_job_id: Option<StandingJobId>,
    /// Refuse the insert (`TaskInsert::SourceCapped`) when the project already has `max`
    /// refs of this source created at or after `since`. Counted and inserted as one guarded
    /// step, so concurrent inserts cannot all pass it.
    pub cap: Option<RefCap>,
}

/// An `ExternalRefDraft`'s cap: at most `max` refs of its source in its project since `since`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefCap {
    pub max: u32,
    pub since: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSourceConfig {
    pub project_id: ProjectId,
    pub source: String,
    pub host: String,
    pub external_project_id: String,
    pub enabled: bool,
    pub trigger: String,
    pub config_json: String,
    pub updated_at: OffsetDateTime,
    /// The standing job imported tasks go to; `None` routes them like any task.
    pub standing_job_id: Option<StandingJobId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalRef {
    pub source: String,
    pub host: String,
    pub external_id: String,
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub canonical_url: String,
    pub metadata_json: String,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSourceEffect {
    pub id: uuid::Uuid,
    /// Queue lease token used to fence completion and retry against stale workers.
    pub lease_token: uuid::Uuid,
    pub source: String,
    pub host: String,
    pub external_id: String,
    pub effect_key: String,
    pub kind: String,
    pub payload_json: String,
    pub attempts: i64,
    pub available_at: OffsetDateTime,
    pub claimed_at: Option<OffsetDateTime>,
    pub lease_until: Option<OffsetDateTime>,
    pub completed_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskSourceEffect {
    pub id: uuid::Uuid,
    pub source: String,
    pub host: String,
    pub external_id: String,
    pub effect_key: String,
    pub kind: String,
    pub payload_json: String,
    pub available_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskSourceEffectClaim {
    pub now: OffsetDateTime,
    pub lease: Duration,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSourceEffectHealth {
    pub pending: i64,
    pub last_error: Option<String>,
    pub retry_at: Option<OffsetDateTime>,
}
