//! Append-only configuration snapshots and extension registry records.
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct AgentSourceWrite {
    pub id: Uuid,
    pub repo: String,
    pub path: String,
    pub reference: String,
    pub revision: String,
    pub policy: String,
    pub mode: String,
    pub applies_to: serde_json::Value,
    pub audience: serde_json::Value,
    pub live_commit: Option<String>,
    pub seen_commit: Option<String>,
    /// [`AgentSource::origin`], written only when the row is created: a re-subscribe never
    /// changes a stored origin (nor gives an owner's own subscription one).
    pub origin: Option<String>,
    pub now: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentSource {
    pub id: Uuid,
    pub repo: String,
    pub path: String,
    pub reference: String,
    pub revision: String,
    pub policy: String,
    pub mode: String,
    pub applies_to: serde_json::Value,
    pub audience: serde_json::Value,
    pub live_commit: Option<String>,
    pub seen_commit: Option<String>,
    /// The licence GitHub reports (an SPDX id), read at the last add or refresh.
    pub license: Option<String>,
    /// How many commits the ref was ahead of `behind_of` at the last add or refresh.
    pub behind_by: Option<i64>,
    pub behind_of: Option<String>,
    /// `official` for the official marketplace subscription Axle's reconcile made; `None`
    /// otherwise. It decides withholding and reconcile, and is set only when the row is
    /// created.
    pub origin: Option<String>,
    /// Fleet runs install this workspace source's approved plugins themselves (the owner
    /// sets it in the UI only, for an `applies_to = "all"` source only).
    pub auto_install: bool,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// A project's switch-off of an agent context source (`kind` `source`, `target` its
/// `owner/repo`) or of one served skill (`kind` `skill`, `target` the skill's name).
#[derive(Debug, Clone, PartialEq)]
pub struct SourceDisable {
    pub project_id: Uuid,
    pub kind: String,
    pub target: String,
    pub created_at: OffsetDateTime,
}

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

/// What `Store::replace_pending_change` supersedes, and the source it holds for: the source
/// `source_id` must still exist at `expect_rev`, or nothing is written.
#[derive(Debug, Clone)]
pub struct PendingChangeReplace {
    pub prefix: String,
    pub source_id: Uuid,
    pub expect_rev: String,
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

/// What `Store::apply_config_snapshot` names (as `StoreError::NotFound`) when its fence, a
/// config sync's lease, no longer holds: the sync lost the binding and writes nothing.
pub const LEASE_LOST: &str = "config sync lease";

/// The effects-queue kind of a project's `.axle/config.toml` sync: one row per project
/// (`effect_key` its id), `payload_ref` a pushed commit no sync has read yet (empty: none).
pub const PROJECT_CONFIG_SYNC: &str = "project_config_sync";

/// How a project's config sync ended (`Store::finish_project_config_sync`).
#[derive(Debug, Clone)]
pub struct ProjectConfigSyncFinish {
    /// The claimed row and its lease token.
    pub id: Uuid,
    pub token: Uuid,
    /// The `payload_ref` the claim saw: cleared only while it is still that, so a push that
    /// lands during the sync is read next.
    pub seen: String,
    /// The read failed: `next` is a retry (after the attempts run out, the row is dead).
    pub failed: bool,
    /// The human-readable forge failure, cleared by a successful read.
    pub error_message: Option<String>,
    /// When to read again (unless a newer push asks for now).
    pub next: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// The scope's workspace config repo as the owner binds it (`axl config bind`).
#[derive(Debug, Clone)]
pub struct ConfigBindingWrite {
    /// The forge's numeric repository id.
    pub repo_id: i64,
    /// `owner/repo`, lower case.
    pub repo: String,
    pub branch: String,
    /// Gated keys and locks from this repo apply without a pending change.
    pub trust_merges: bool,
    pub now: OffsetDateTime,
}

/// The scope's workspace config repo and its sync state.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ConfigBinding {
    pub repo_id: i64,
    pub repo: String,
    pub branch: String,
    pub trust_merges: bool,
    /// A pushed commit no sync has read yet.
    pub pending_commit: Option<String>,
    /// The commit the last finished sync read.
    pub synced_commit: Option<String>,
    /// Why the last sync failed or refused the file; `None` after a good one.
    pub last_error: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub synced_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// The token of the sync holding the binding: set on `Store::claim_config_sync`'s result
    /// only (the effects queue holds the lease); other reads leave it `None`.
    #[serde(skip)]
    pub sync_lease: Option<String>,
}

/// The effects-queue lease token of a workspace config sync: the queue's token is a UUID, a
/// caller's sync token (`Store::claim_config_sync`) any string.
pub fn config_sync_lease_token(token: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, token.as_bytes())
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
    /// An approval (true) clears an `mcp-tool`'s tool-list pin, so the next read pins anew;
    /// a state change (false) keeps the pin as stored, in the same statement, so it never
    /// overwrites a pin made meanwhile.
    pub clears_pin: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionApproval {
    pub project_id: Uuid,
    pub registry_id: Uuid,
    pub name: String,
    pub version: String,
    pub checksum: String,
    pub permissions: serde_json::Value,
    pub mode: String,
    pub state: String,
    pub updated_at: OffsetDateTime,
    /// The tool-list hash an `mcp-tool` extension is pinned to; `None`: not yet pinned.
    pub tools_hash: Option<String>,
}

/// One exact approval: project, registry, name, version and checksum.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExtensionKey {
    pub project_id: Uuid,
    pub registry_id: Uuid,
    pub name: String,
    pub version: String,
    pub checksum: String,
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

/// Atomic approval of an extension config change: approval states, their audits, the active
/// config snapshot and the pending decision either all land or none do.
#[derive(Debug, Clone)]
pub struct ExtensionConfigReviewWrite {
    pub pending_id: Uuid,
    pub actor: String,
    pub now: OffsetDateTime,
    pub snapshot: ConfigSnapshotWrite,
    pub approvals: Vec<ExtensionApprovalWrite>,
    pub audits: Vec<ExtensionAuditWrite>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ExtensionAudit {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub registry_id: Option<Uuid>,
    pub extension_name: Option<String>,
    pub action: String,
    pub outcome: Option<String>,
    pub actor: Option<String>,
    pub created_at: OffsetDateTime,
}

/// One accepted read of a registry's index, published in one transaction by
/// `Store::publish_registry_read`: the history check, the blob, the snapshot and the
/// registry row land together or not at all, one read per registry at a time.
#[derive(Debug, Clone)]
pub struct RegistryReadWrite {
    /// The registry as read; `id` is used only when no row exists for its repo yet.
    pub registry: ExtensionRegistryWrite,
    /// A refresh: only a registry that exists, is not `removed` and still has
    /// `registry.rev` (the revision the refresh read), and only its commit moves.
    pub refresh: bool,
    pub blob: ConfigBlobWrite,
    pub snapshot_id: Uuid,
    pub path: String,
    /// `{"entries": [{"name", "version", "checksum", …}]}`.
    pub parsed_json: serde_json::Value,
    /// How many earlier `valid` reads of the registry the entries are checked against.
    pub history: u32,
}

/// Applies a reviewed config subscription change and decides its pending row atomically.
#[derive(Debug, Clone)]
pub struct RegistryConfigReviewWrite {
    pub pending_id: Uuid,
    pub actor: String,
    pub now: OffsetDateTime,
    pub snapshot: ConfigSnapshotWrite,
    pub replaces: Uuid,
    /// When the review drops a subscription: every live config snapshot it read to decide
    /// whether another layer still declares it. The review is refused unless these are still
    /// exactly the live layers, so a layer changed or added since cannot be missed. Empty
    /// when nothing is dropped.
    pub live_layers: Vec<Uuid>,
    pub reads: Vec<RegistryReadWrite>,
    pub removals: Vec<Uuid>,
    pub audits: Vec<ExtensionAuditWrite>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RegistryReadOutcome {
    Published(ExtensionRegistry),
    /// `name version` of each entry whose checksum differs from an earlier read's.
    ChecksumChanged(Vec<String>),
    /// A refresh of a registry that is unknown or removed.
    NotFound,
    /// A refresh whose revision an add changed while it read.
    Superseded,
}

fn entry_keys(parsed: &serde_json::Value) -> Vec<(&str, &str, &str)> {
    parsed["entries"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    Some((
                        e["name"].as_str()?,
                        e["version"].as_str()?,
                        e["checksum"].as_str()?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Adds to `changed` each entry of `new` whose name and version an `earlier` read has with
/// another checksum: a published version never changes.
pub fn checksums_changed(
    earlier: &serde_json::Value,
    new: &serde_json::Value,
    changed: &mut Vec<String>,
) {
    let old = entry_keys(earlier);
    for (name, version, sum) in entry_keys(new) {
        let key = format!("{name} {version}");
        if old
            .iter()
            .any(|(n, v, c)| *n == name && *v == version && *c != sum)
            && !changed.contains(&key)
        {
            changed.push(key);
        }
    }
}

/// A validated override, the reviewed project row (None if inherited) and the
/// effective value and source the owner reviewed.
#[derive(Debug, Clone, Copy)]
pub struct PackSetting<'a> {
    pub key: &'a str,
    pub expected: Option<&'a serde_json::Value>,
    pub from: &'a serde_json::Value,
    pub source: crate::settings::Source,
    pub commit: Option<&'a str>,
    pub value: &'a serde_json::Value,
}

impl PackSetting<'_> {
    pub(super) fn matches(&self, effective: &crate::settings::Effective) -> bool {
        effective.get(self.key).is_some_and(|current| {
            !current.locked
                && current.source == self.source
                && current.commit.as_deref() == self.commit
                && &current.value == self.from
                && current.project.as_ref() == self.expected
        })
    }
}

/// One `event-sink`'s delivery state for the project that approved it (spec section 10).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct EventSink {
    pub project_id: Uuid,
    pub registry_id: Uuid,
    pub name: String,
    /// The last outbox `seq` delivered or skipped; the next event is after it.
    pub cursor_seq: i64,
    /// Consecutive failed attempts of the event after the cursor.
    pub failures: i32,
    #[serde(with = "time::serde::rfc3339::option")]
    pub next_attempt_at: Option<OffsetDateTime>,
    /// The class of the last failure (`RemoteError::class`), never remote text.
    pub last_error: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_delivered_at: Option<OffsetDateTime>,
    /// The claimer's holder name: set on `Store::claim_event_sink`'s result only (the
    /// effects queue holds the lease); other reads leave it `None`.
    #[serde(skip)]
    pub lease_holder: Option<String>,
    /// Shared effects-queue token; never sent to clients.
    #[serde(skip)]
    pub lease_token: Option<Uuid>,
    #[serde(skip)]
    pub lease_until: Option<OffsetDateTime>,
    /// The first approval's time (`EventSinkClaim::start_after`), set once: no event written
    /// before it is sent, whatever its `seq`.
    #[serde(with = "time::serde::rfc3339::option")]
    pub start_after: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// `Store::claim_event_sink`: when the sink has no row, one is created whose cursor is just
/// before the first outbox event written at or after `start_after` (its approval), else at
/// the newest event, so no event since is skipped even when timestamps and sequence numbers
/// order a little differently, and `start_after` is kept on the row as its cutoff (never
/// changed after); then its lease is taken as `holder` until `until` when it is free and the sink
/// is due.
#[derive(Debug, Clone)]
pub struct EventSinkClaim {
    pub project_id: Uuid,
    pub registry_id: Uuid,
    pub name: String,
    pub start_after: OffsetDateTime,
    pub holder: String,
    pub until: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// `Store::settle_event_sink`: the outcome of one delivery pass of the sink `holder` leases.
#[derive(Debug, Clone)]
pub struct EventSinkSettle {
    pub project_id: Uuid,
    pub registry_id: Uuid,
    pub name: String,
    pub holder: String,
    pub lease_token: Uuid,
    pub cursor_seq: i64,
    pub failures: i32,
    pub next_attempt_at: Option<OffsetDateTime>,
    pub last_error: Option<String>,
    /// Set when the pass delivered an event; `None` keeps the stored time.
    pub delivered_at: Option<OffsetDateTime>,
    /// Switches the sink off: the `enabled` approval of this version and checksum becomes
    /// `stopped`, in the same transaction.
    pub stop: Option<(String, String)>,
    /// Appended in the same transaction (a state change: first failure, stopped).
    pub audit: Option<ExtensionAuditWrite>,
    pub now: OffsetDateTime,
}
