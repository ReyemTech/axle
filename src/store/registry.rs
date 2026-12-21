//! Append-only configuration snapshots and extension registry records.
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct ConfigSnapshotWrite {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub source_id: Option<Uuid>,
    pub commit_sha: String,
    pub path: String,
    pub blob_sha: Option<String>,
    pub parsed_json: Option<serde_json::Value>,
    pub errors: serde_json::Value,
    pub state: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigSnapshot {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub source_id: Option<Uuid>,
    pub commit_sha: String,
    pub path: String,
    pub blob_sha: Option<String>,
    pub parsed_json: Option<serde_json::Value>,
    pub errors: serde_json::Value,
    pub state: String,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct ConfigBlobWrite {
    pub sha: String,
    pub content: Vec<u8>,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct SnapshotFileWrite {
    pub snapshot_id: Uuid,
    pub path: String,
    pub blob_sha: String,
}

#[derive(Debug, Clone)]
pub struct PendingChangeWrite {
    pub id: Uuid,
    pub kind: String,
    pub subject: String,
    pub from_value: Option<serde_json::Value>,
    pub to_value: Option<serde_json::Value>,
    pub snapshot_id: Option<Uuid>,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingChange {
    pub id: Uuid,
    pub kind: String,
    pub subject: String,
    pub from_value: Option<serde_json::Value>,
    pub to_value: Option<serde_json::Value>,
    pub snapshot_id: Option<Uuid>,
    pub state: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct ExtensionRegistryWrite {
    pub id: Uuid,
    pub forge: String,
    pub host: String,
    pub repo: String,
    pub commit_sha: Option<String>,
    /// The revision it was added at (`owner/repo@rev`); `None`: the default branch.
    pub rev: Option<String>,
    pub state: String,
    pub now: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionRegistry {
    pub id: Uuid,
    pub forge: String,
    pub host: String,
    pub repo: String,
    pub commit_sha: Option<String>,
    pub rev: Option<String>,
    pub state: String,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct ExtensionApprovalWrite {
    pub project_id: Uuid,
    pub registry_id: Uuid,
    pub name: String,
    pub version: String,
    pub checksum: String,
    pub permissions: serde_json::Value,
    pub mode: String,
    pub state: String,
    pub now: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct ExtensionAuditWrite {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub registry_id: Option<Uuid>,
    pub extension_name: Option<String>,
    pub action: String,
    pub outcome: Option<String>,
    pub actor: Option<String>,
    pub created_at: OffsetDateTime,
}
