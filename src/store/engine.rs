//! The delivery engine's work queue: one row per PR (or per repo), claimed under a lease (see
//! `Store::enqueue_engine_work` and neighbours).
//!
//! A PR is named by its forge-neutral key `(forge, host, repo_path, number)`. `number` 0 is
//! the whole repo ([`REPO_WORK`]); PR and MR numbers start at 1.

use std::fmt;
use std::str::FromStr;

use time::OffsetDateTime;
use uuid::Uuid;

/// `number` of the queue row that stands for a whole repo.
pub const REPO_WORK: i64 = 0;

/// The forge-neutral name of a PR: `repo_path` is `owner/name` (or a nested group path) on
/// `host`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrKey {
    pub forge: String,
    pub host: String,
    pub repo_path: String,
    pub number: i64,
}

/// Why a PR is queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkReason {
    /// The periodic sweep; it never pulls a backed-off row forward.
    Reconcile,
    /// Something happened (a webhook, a wake); it lowers `not_before`.
    Nudge,
}

impl WorkReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reconcile => "reconcile",
            Self::Nudge => "nudge",
        }
    }
}

impl fmt::Display for WorkReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkReason {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "reconcile" => Ok(Self::Reconcile),
            "nudge" => Ok(Self::Nudge),
            other => Err(format!("unknown work reason {other:?}")),
        }
    }
}

/// Where a queue row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkState {
    Queued,
    /// A worker holds it until `lease_until`; after that another may take it over.
    Leased,
}

impl WorkState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Leased => "leased",
        }
    }
}

impl fmt::Display for WorkState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "leased" => Ok(Self::Leased),
            other => Err(format!("unknown work state {other:?}")),
        }
    }
}

/// Work to queue (`Store::enqueue_engine_work`).
#[derive(Debug, Clone)]
pub struct NewEngineWork<'a> {
    pub key: &'a PrKey,
    pub reason: WorkReason,
    pub not_before: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// A queue row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineWork {
    pub id: Uuid,
    pub key: PrKey,
    pub reason: WorkReason,
    pub state: WorkState,
    pub not_before: OffsetDateTime,
    pub lease_token: Option<Uuid>,
    pub lease_until: Option<OffsetDateTime>,
    pub attempts: i64,
    /// A nudge or reconcile arrived while the row was leased: run it once more.
    pub requeue: bool,
    pub last_error: Option<String>,
    pub last_error_class: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// How a worker ends the row it holds (`Store::finish_engine_work`).
#[derive(Debug, Clone, Copy)]
pub enum WorkEnd<'a> {
    Done,
    Retry {
        not_before: OffsetDateTime,
        error_class: &'a str,
        error: &'a str,
    },
}

/// Rows deleted per batch by `Store::prune_engine_log`.
pub const ENGINE_PRUNE_BATCH: u32 = 5_000;

/// The last observed state of a PR, to write (`Store::upsert_pr_snapshot`). `credential` is a
/// label such as `env:AXL_GITHUB_TOKEN`, never token text.
#[derive(Debug, Clone)]
pub struct SnapshotWrite<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub base_sha: &'a str,
    pub state: &'a str,
    pub draft: bool,
    pub ci: &'a str,
    pub merge_state: &'a str,
    pub patch_hash: Option<&'a str>,
    pub snapshot: &'a serde_json::Value,
    pub credential: &'a str,
    pub taken_at: OffsetDateTime,
}

/// A stored PR snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSnapshot {
    pub key: PrKey,
    pub head_sha: String,
    pub base_sha: String,
    pub state: String,
    pub draft: bool,
    pub ci: String,
    pub merge_state: String,
    pub patch_hash: Option<String>,
    pub snapshot: serde_json::Value,
    pub credential: String,
    pub taken_at: OffsetDateTime,
}

/// What `Store::prune_engine_log` deleted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EnginePruned {
    pub actions: u64,
    pub snapshots: u64,
}
