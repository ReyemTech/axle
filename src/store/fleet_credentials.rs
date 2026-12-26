//! Scoped metadata and sealed provider API credentials for Fleet nodes.

use time::OffsetDateTime;

use crate::domain::{FleetNodeId, FleetRunId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetCredentialMetadata {
    pub id: String,
    pub provider: String,
    pub config_version: i64,
    pub status: String,
    pub config: serde_json::Value,
    pub created_at: OffsetDateTime,
    pub expires_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetCredentialBinding {
    pub credential_id: String,
    pub harness: String,
    /// `None` is the any-node fallback for this harness.
    pub node_id: Option<FleetNodeId>,
}

#[derive(Debug, Clone)]
pub struct FleetCredentialWrite {
    pub id: String,
    pub provider: String,
    pub config_version: i64,
    pub status: String,
    pub config: serde_json::Value,
    pub sealed: Vec<u8>,
    pub key_id: String,
    pub created_at: OffsetDateTime,
    pub expires_at: Option<OffsetDateTime>,
}

/// An append-only, secret-free record of an owner changing a Fleet credential or binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetCredentialAuditRecord {
    pub id: String,
    pub action: String,
    pub actor: String,
    pub credential_id: String,
    pub provider: String,
    pub config_version: i64,
    pub harness: Option<String>,
    pub node_id: Option<FleetNodeId>,
    pub at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedFleetCredential {
    pub credential_id: String,
    pub provider: String,
    pub config_version: i64,
    pub config: serde_json::Value,
    pub sealed: Vec<u8>,
    pub key_id: String,
    pub binding: FleetCredentialBinding,
}

#[derive(Debug, Clone, Copy)]
pub struct FleetCredentialFetch {
    pub run: FleetRunId,
    pub node: FleetNodeId,
    pub epoch: i64,
    pub now: OffsetDateTime,
}
