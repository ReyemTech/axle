//! The `fleet` area: enrolled nodes, the run queue, run events, logs and sealed per-run
//! GitHub tokens (plan `2026-12-21-fleets-2-run-queue-and-node.md` §5.1). Both backends
//! implement the same guarded statements; the rules both share live here.

use time::{Duration, OffsetDateTime};

use crate::domain::{FleetNodeId, FleetRunId, ProjectId, SessionId, TaskId, TokenId};
pub use crate::shared::fleet::{HarnessOffer, LogChunk};

/// How long a claim's lease runs without a heartbeat renewing it.
pub const RUN_LEASE: Duration = Duration::minutes(2);
/// A node with no heartbeat for this long is offline.
pub const NODE_OFFLINE_AFTER: Duration = Duration::seconds(90);
/// Most log bytes one run keeps.
pub const LOG_CAP_BYTES: i64 = 2 * 1024 * 1024;
/// Most bytes of a finished run's log tail kept on its row.
pub const LOG_TAIL_MAX: usize = 16 * 1024;
/// A run token outlives its run's deadline by this much (the harness may still be ending).
pub const RUN_TOKEN_GRACE: Duration = Duration::minutes(15);
/// The statuses of a live run: it holds its task's reservation.
pub const RUN_LIVE_STATUSES: [RunStatus; 4] = [
    RunStatus::Queued,
    RunStatus::Claimed,
    RunStatus::Preparing,
    RunStatus::Running,
];

/// Failed-start and lost-lease retries park after this many attempts in one chain.
pub const MAX_LOST_ATTEMPT_CHAIN: u32 = 3;

macro_rules! words {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl std::str::FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, String> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(format!(concat!("unknown ", stringify!($name), " {:?}"), other)),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

words!(NodeStatus {
    Active => "active",
    Draining => "draining",
    Removed => "removed",
});

words!(RunStatus {
    Queued => "queued",
    Claimed => "claimed",
    Preparing => "preparing",
    Running => "running",
    Finished => "finished",
    Failed => "failed",
    Lost => "lost",
    Cancelled => "cancelled",
    TimedOut => "timed_out",
});

impl RunStatus {
    pub fn is_live(self) -> bool {
        RUN_LIVE_STATUSES.contains(&self)
    }
}

words!(RunOutcome {
    Completed => "completed",
    PlanSubmitted => "plan_submitted",
    Blocked => "blocked",
    Released => "released",
    NoProgress => "no_progress",
});

words!(RunPurpose {
    Plan => "plan",
    Work => "work",
    Followup => "followup",
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetNode {
    pub id: FleetNodeId,
    pub name: String,
    pub token_id: TokenId,
    pub status: NodeStatus,
    pub capacity: u32,
    pub labels: Vec<String>,
    pub harnesses: Vec<HarnessOffer>,
    /// `sandboxed` or `full`.
    pub permission_profile: String,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
    pub last_heartbeat_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub removed_at: Option<OffsetDateTime>,
}

impl FleetNode {
    /// A heartbeat within `NODE_OFFLINE_AFTER` of `now`.
    pub fn online(&self, now: OffsetDateTime) -> bool {
        self.last_heartbeat_at
            .is_some_and(|t| now - t < NODE_OFFLINE_AFTER)
    }

    /// Reports the label `executor:k8s`: its harnesses cannot sign in, only run on a vault
    /// API key.
    pub fn is_k8s(&self) -> bool {
        self.labels.iter().any(|l| l == "executor:k8s")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetRun {
    pub id: FleetRunId,
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub node_id: Option<FleetNodeId>,
    /// Kept for history: the node's name when it claimed the run.
    pub node_name: Option<String>,
    pub slot: Option<u32>,
    pub session_id: Option<SessionId>,
    pub harness: String,
    pub purpose: RunPurpose,
    pub status: RunStatus,
    pub outcome: Option<RunOutcome>,
    pub attempt: u32,
    pub retry_of: Option<FleetRunId>,
    pub requested_by: String,
    pub reason: String,
    pub max_runtime_minutes: u32,
    pub max_retries: u32,
    pub lease_expires_at: Option<OffsetDateTime>,
    pub lease_epoch: i64,
    pub deadline_at: Option<OffsetDateTime>,
    pub queued_at: OffsetDateTime,
    pub claimed_at: Option<OffsetDateTime>,
    pub started_at: Option<OffsetDateTime>,
    pub ended_at: Option<OffsetDateTime>,
    pub exit_code: Option<i32>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub summary: Option<String>,
    pub error: Option<String>,
    /// The last output lines the node kept (`LOG_TAIL_MAX`), stored with `finish`: what a
    /// capped log no longer holds.
    pub log_tail: Option<String>,
    pub run_token_id: Option<TokenId>,
    pub log_bytes: i64,
    /// Placement: only the node of this name claims the run.
    pub require_node: Option<String>,
    /// Placement: only a node carrying every one of these labels claims the run.
    pub require_labels: Vec<String>,
}

/// A run to queue (`Store::fleet_queue_run`).
#[derive(Debug, Clone)]
pub struct NewRun {
    pub id: FleetRunId,
    pub task: TaskId,
    pub harness: String,
    pub purpose: RunPurpose,
    pub requested_by: String,
    /// `manual` in phase 2.
    pub reason: String,
    pub max_runtime_minutes: u32,
    pub max_retries: u32,
    /// Placement (`FleetRun::require_node`).
    pub require_node: Option<String>,
    /// Placement (`FleetRun::require_labels`); empty means any.
    pub require_labels: Vec<String>,
    pub now: OffsetDateTime,
    /// Autonomy's queue (the nodes' capacity, capped by `FleetLimits::max_concurrent_runs`):
    /// refused with `QueueRefusal::Limit` while the scope already has this many live runs.
    /// `None` for the human's **Run on fleet**, which stays queued until a claim admits it.
    pub max_live: Option<u32>,
    /// Autonomy's queue: refused while a session is reserved for the task (a wake about to
    /// claim it), so a session and a run never both take it.
    pub unreserved_only: bool,
}

impl FleetRun {
    /// The run's selector in words (`node macmini, labels arm64, executor:docker`), `None`
    /// when any node may claim it.
    pub fn selector(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(node) = &self.require_node {
            parts.push(format!("node {node}"));
        }
        if !self.require_labels.is_empty() {
            parts.push(format!("labels {}", self.require_labels.join(", ")));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// Whether `node` matches the run's selector (the claim's own rule).
    pub fn placeable_on(&self, node: &FleetNode) -> bool {
        placeable(node, self.require_node.as_deref(), &self.require_labels)
    }
}

/// Whether `node` matches a selector, the claim's own rule: it is the named node, if one is
/// named, and carries every one of `labels`.
pub fn placeable(node: &FleetNode, name: Option<&str>, labels: &[String]) -> bool {
    name.is_none_or(|n| n == node.name) && labels.iter().all(|l| node.labels.contains(l))
}

/// Labels as stored in `require_labels_json`: `NULL` for none.
pub fn labels_json(labels: &[String]) -> Option<String> {
    (!labels.is_empty()).then(|| serde_json::to_string(labels).unwrap_or_default())
}

/// Why `fleet_queue_run` queued nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueRefusal {
    NoTask,
    /// The task already has a live run.
    AlreadyLive(FleetRunId),
    /// The task is not open, its claim has not lapsed, and no ended run of it holds it.
    NotEligible(crate::domain::TaskStatus),
    /// `NewRun::max_live` live runs in the scope already.
    Limit(u32),
}

/// What a node offers a claim: the harnesses it may run now (signed in, at an accepted
/// version), and a run token minted by the service (only its hash is stored).
#[derive(Debug, Clone)]
pub struct ClaimOffer {
    pub harnesses: Vec<String>,
    pub token_id: TokenId,
    pub token_hash: String,
    pub now: OffsetDateTime,
    /// `FleetLimits::max_concurrent_runs`: no claim while the scope holds this many
    /// claimed, preparing or running runs.
    pub max_running: Option<u32>,
    /// Harnesses whose account on this node is at autonomy's subscription limit: the claim
    /// skips autonomy's runs (`reason = 'autonomy'`) on them, a human's runs still go.
    pub held_autonomy: Vec<String>,
}

/// A node's heartbeat (`Store::fleet_heartbeat`).
#[derive(Debug, Clone)]
pub struct HeartbeatReport {
    pub harnesses: Vec<HarnessOffer>,
    pub capacity: u32,
    pub labels: Vec<String>,
    /// The runs the node runs: `(run, epoch)`.
    pub active: Vec<(FleetRunId, i64)>,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub permission_profile: String,
    /// `Some(true)` drains, `Some(false)` undrains.
    pub drain: Option<bool>,
    pub now: OffsetDateTime,
}

/// What a heartbeat tells the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatOutcome {
    pub drain: bool,
    /// Listed runs that are no longer this node's live claim at that epoch.
    pub cancel: Vec<FleetRunId>,
}

/// What a log upload did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogAppend {
    pub accepted: u32,
    /// The run reached its cap: the node stops sending.
    pub capped: bool,
}

/// How a run ended, as the node reports it (`Store::fleet_finish`).
#[derive(Debug, Clone)]
pub struct RunFinish {
    pub exit_code: i32,
    pub summary: Option<String>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub error: Option<String>,
    /// The node's last output lines; stored cut to `LOG_TAIL_MAX`.
    pub log_tail: Option<String>,
    pub auth_failed: bool,
    pub now: OffsetDateTime,
}

impl RunFinish {
    /// `finished` for a clean exit, else `failed`.
    pub fn status(&self) -> RunStatus {
        if self.exit_code == 0 && !self.auth_failed && self.error.is_none() {
            RunStatus::Finished
        } else {
            RunStatus::Failed
        }
    }
}

/// A run `fleet_expire` ended, and the retry it queued in the same transaction.
#[derive(Debug, Clone)]
pub struct ExpiredRun {
    pub run: FleetRun,
    pub retry: Option<FleetRun>,
}

/// One run event (append-only).
#[derive(Debug, Clone, PartialEq)]
pub struct RunEvent {
    pub id: uuid::Uuid,
    pub run_id: FleetRunId,
    pub at: OffsetDateTime,
    pub kind: String,
    pub detail: serde_json::Value,
}

/// One stored log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLogLine {
    pub seq: i64,
    pub at: OffsetDateTime,
    pub stream: String,
    pub text: String,
}

/// Which runs `fleet_runs` lists, newest first (`ended_only`: latest-ended first).
#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    pub task: Option<TaskId>,
    pub live_only: bool,
    /// Only runs that ended and have no outcome yet: settlements to retry.
    pub unsettled: bool,
    /// Only runs that ended, the latest-ended first.
    pub ended_only: bool,
    pub limit: u32,
}

/// A sealed per-run GitHub token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunGithubToken {
    pub id: uuid::Uuid,
    pub run_id: FleetRunId,
    pub sealed: String,
    pub key_id: String,
    pub expires_at: OffsetDateTime,
}

/// A run's short id: `run-` plus the last 8 hex digits of its id.
pub fn run_short(run: FleetRunId) -> String {
    let hex = run.to_string();
    format!("run-{}", &hex[hex.len() - 8..])
}

/// The 8 lowercase hex digits of a `run-xxxxxxxx` short id.
pub fn run_short_tail(short: &str) -> Option<String> {
    let lower = short.trim().to_ascii_lowercase();
    let hex = lower.strip_prefix("run-")?;
    (hex.len() == 8 && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| hex.to_string())
}

/// The label of a run token.
pub fn run_token_label(run: FleetRunId) -> String {
    format!("fleet {}", run_short(run))
}

/// The last at most `max` bytes of `text`, starting on a character boundary.
pub fn tail_of(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tails_keep_the_end_on_a_character_boundary() {
        assert_eq!(tail_of("hello", 10), "hello");
        assert_eq!(tail_of("hello", 3), "llo");
        assert_eq!(tail_of("aé", 1), "");
        assert_eq!(tail_of("aéb", 2), "b");
    }
}
