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
    /// What queued it; sets the row's priority (`WorkOrigin::priority`).
    pub origin: WorkOrigin,
    /// The origin's detail, shown beside it: a webhook's event and delivery id.
    pub origin_detail: Option<&'a str>,
    pub not_before: OffsetDateTime,
    pub now: OffsetDateTime,
}

/// A queue row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineWork {
    pub id: Uuid,
    pub key: PrKey,
    pub reason: WorkReason,
    /// Claimed highest first: the highest `WorkOrigin::priority` queued since the last claim.
    pub priority: i64,
    /// What queued it (at `priority`), and that origin's detail.
    pub origin: WorkOrigin,
    pub origin_detail: Option<String>,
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
    /// Bumped by every write of the row (a full read's upsert, a `replace_pr_snapshot`): the
    /// compare-and-swap token a patch writes back under. 0 for a row never rewritten.
    pub revision: i64,
}

/// What `Store::prune_engine_log` deleted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EnginePruned {
    pub actions: u64,
    pub snapshots: u64,
    pub shadow_diffs: u64,
    pub observations: u64,
}

/// The longest `engine_observations.error` kept, in characters.
pub const OBSERVATION_ERROR_MAX: usize = 500;

/// `error` cut to `OBSERVATION_ERROR_MAX` characters (on a char boundary).
pub fn cut_observation_error(error: &str) -> &str {
    match error.char_indices().nth(OBSERVATION_ERROR_MAX) {
        Some((at, _)) => &error[..at],
        None => error,
    }
}

/// One finished work item to log (`Store::record_engine_observation`). `id` is the lease
/// token of the claim it finished, so writing the same claim twice keeps one row. `error`
/// never carries token text; the store cuts it to `OBSERVATION_ERROR_MAX` characters.
#[derive(Debug, Clone)]
pub struct NewEngineObservation<'a> {
    pub id: Uuid,
    pub key: &'a PrKey,
    pub reason: WorkReason,
    pub attempt: i64,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub duration_ms: i64,
    pub outcome: ObserveOutcome,
    pub error_class: Option<&'a str>,
    pub error: Option<&'a str>,
    pub prs_read: i64,
    pub written: i64,
    pub truncated: bool,
    /// Why it ran and the read paths it used.
    pub source: &'a Source,
}

/// A row of the observe log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineObservation {
    pub id: Uuid,
    pub key: PrKey,
    pub reason: WorkReason,
    pub attempt: i64,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
    pub duration_ms: i64,
    pub outcome: ObserveOutcome,
    pub error_class: Option<String>,
    pub error: Option<String>,
    pub prs_read: i64,
    pub written: i64,
    pub truncated: bool,
    /// `None`: logged before sources were recorded.
    pub source: Option<Source>,
}

/// Observations since a time, by outcome, error class and origin
/// (`Store::engine_observation_tally`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationTally {
    pub outcome: ObserveOutcome,
    pub error_class: Option<String>,
    /// `None`: logged before origins were recorded.
    pub origin: Option<WorkOrigin>,
    pub count: i64,
}

/// Snapshots stored for one repo (`Store::engine_snapshot_counts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSnapshotCount {
    pub forge: String,
    pub host: String,
    pub repo_path: String,
    pub total: i64,
    pub open: i64,
}

/// The most queue rows `Store::list_engine_work` returns, whatever the caller asks.
pub const ENGINE_WORK_LIST_MAX: u32 = 500;

/// Defines a stored word enum: `as_str`, `Display` and `FromStr` over the same words.
macro_rules! stored_word {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $word:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($(#[$vmeta])* $variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $word),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($word => Ok(Self::$variant),)+
                    other => Err(format!(concat!("unknown ", stringify!($name), " {:?}"), other)),
                }
            }
        }
    };
}

stored_word!(
    /// What queued a work item, and so its priority.
    WorkOrigin {
        /// A GitHub webhook's hint.
        Webhook => "webhook",
        /// A rule asked for a fresh read (or a task change the rules follow).
        Rule => "rule",
        /// The owner asked (**Recheck now**, a merge or auto-merge change in the UI).
        Manual => "manual",
        /// The periodic sweep.
        Reconcile => "reconcile",
    }
);

impl WorkOrigin {
    pub const ALL: [WorkOrigin; 4] = [Self::Webhook, Self::Rule, Self::Manual, Self::Reconcile];

    /// Claimed highest first: manual, then rule, then webhook; reconcile last.
    pub fn priority(self) -> i64 {
        match self {
            Self::Manual => 30,
            Self::Rule => 20,
            Self::Webhook => 10,
            Self::Reconcile => 0,
        }
    }
}

stored_word!(
    /// How the engine got its data.
    ReadPath {
        Graphql => "graphql",
        Rest => "rest",
        /// GitHub answered a conditional REST request 304 Not Modified: the kept answer,
        /// at no rate-limit cost.
        Rest304 => "rest304",
        /// A webhook payload patched the stored snapshot, with no forge read.
        Patch => "patch",
    }
);

impl ReadPath {
    /// The paths stored rows can hold, which the Activity source filter offers.
    pub const ALL: [ReadPath; 4] = [Self::Graphql, Self::Rest, Self::Rest304, Self::Patch];

    /// The path in words, for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Patch => "webhook patch",
            Self::Rest304 => "REST 304",
            other => other.as_str(),
        }
    }
}

/// Where an engine row's data came from and why it ran: the origin of its work, that
/// origin's detail (a webhook's event and delivery id) and the read paths used, in first-use
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub origin: WorkOrigin,
    pub detail: Option<String>,
    pub reads: Vec<ReadPath>,
}

impl Source {
    pub fn new(origin: WorkOrigin, detail: Option<String>) -> Self {
        Self {
            origin,
            detail,
            reads: Vec::new(),
        }
    }

    /// The read paths as stored, each once, in first-use order.
    fn stored_words(&self) -> Vec<&'static str> {
        let mut words = Vec::new();
        for w in self.reads.iter().map(|r| r.as_str()) {
            if !words.contains(&w) {
                words.push(w);
            }
        }
        words
    }

    /// The `reads` column: comma-separated words.
    pub fn reads_text(&self) -> String {
        self.stored_words().join(",")
    }

    /// From the stored columns; `None` when `origin` is NULL (not recorded).
    pub fn from_columns(
        origin: Option<&str>,
        detail: Option<String>,
        reads: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let Some(origin) = origin else {
            return Ok(None);
        };
        let reads = reads
            .unwrap_or_default()
            .split(',')
            // A word a later release added is skipped, so its rows still read here.
            .filter_map(|w| w.parse().ok())
            .collect();
        Ok(Some(Self {
            origin: origin.parse()?,
            detail,
            reads,
        }))
    }

    /// As kept in a snapshot's JSON (`source`).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "origin": self.origin.as_str(),
            "detail": self.detail,
            "reads": self.stored_words(),
        })
    }

    /// Read back from `to_json`; `None` when absent or unreadable.
    pub fn from_json(v: &serde_json::Value) -> Option<Self> {
        let reads = v
            .get("reads")?
            .as_array()?
            .iter()
            .filter_map(|r| r.as_str()?.parse().ok())
            .collect();
        Some(Self {
            origin: v.get("origin")?.as_str()?.parse().ok()?,
            detail: v.get("detail").and_then(|d| d.as_str()).map(str::to_string),
            reads,
        })
    }
}

#[cfg(test)]
mod read_path_tests {
    use super::{ReadPath, Source, WorkOrigin};

    #[test]
    fn rest304_is_a_stored_read_path_and_available_filter() {
        let source = Source {
            origin: WorkOrigin::Manual,
            detail: None,
            reads: vec![ReadPath::Rest304],
        };

        assert!(ReadPath::ALL.contains(&ReadPath::Rest304));
        assert_eq!(ReadPath::Rest304.label(), "REST 304");
        assert_eq!(source.reads_text(), "rest304");
        assert_eq!(source.to_json()["reads"], serde_json::json!(["rest304"]));
    }
}

stored_word!(
    /// How one observe ended.
    ObserveOutcome { Ok => "ok", Failed => "failed" }
);

stored_word!(
    /// Whether a rule decided to act or to skip.
    DecisionKind { Action => "action", Skip => "skip" }
);

stored_word!(
    /// `shadow`: recorded, never sent. `live`: the executor performs it (DE 7/8).
    ActionMode { Shadow => "shadow", Live => "live" }
);

stored_word!(
    /// What happened to a decision. `pending`: decided and not sent (every shadow action).
    ActionOutcome {
        Pending => "pending",
        Done => "done",
        Failed => "failed",
        Skipped => "skipped",
    }
);

stored_word!(
    /// How an engine decision compares with what the old poller did.
    ShadowVerdict {
        Match => "match",
        EngineOnly => "engine_only",
        OldOnly => "old_only",
        Mismatch => "mismatch",
    }
);

/// The most `engine_actions` rows the Engine page lists.
pub const ENGINE_ACTIONS_LIMIT: u32 = 200;
/// The most rows one engine log read returns, whatever the caller asks.
pub const ENGINE_LIST_MAX: u32 = 500;

/// One decision to record (`Store::record_engine_action`). `credential` is a
/// `CredentialSource::key` such as `env:AXL_GITHUB_MERGE_TOKEN`, never token text.
#[derive(Debug, Clone)]
pub struct EngineActionWrite<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub rule: &'a str,
    pub task_id: Option<Uuid>,
    pub decision: DecisionKind,
    pub action_kind: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
    pub reason: &'a str,
    pub mode: ActionMode,
    pub outcome: ActionOutcome,
    pub error_class: Option<&'a str>,
    pub credential: Option<&'a str>,
    pub detail: &'a serde_json::Value,
    /// Where the decision's snapshot came from (`None`: not recorded on it).
    pub source: Option<&'a Source>,
    pub now: OffsetDateTime,
}

/// A row of the engine's decision log: one per (PR, head, rule, decision, task). A repeat of
/// the same decision for the same task bumps `last_seen_at` and `seen_count`. The executor
/// coalesces identical skips for one hour before it calls the store.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineAction {
    pub id: Uuid,
    pub key: PrKey,
    pub head_sha: String,
    pub rule: String,
    pub task_id: Option<Uuid>,
    pub decision: DecisionKind,
    pub action_kind: Option<String>,
    pub idempotency_key: Option<String>,
    pub reason: String,
    pub mode: ActionMode,
    pub outcome: ActionOutcome,
    pub error_class: Option<String>,
    pub credential: Option<String>,
    pub detail: serde_json::Value,
    pub first_seen_at: OffsetDateTime,
    pub last_seen_at: OffsetDateTime,
    pub seen_count: i64,
    pub finished_at: Option<OffsetDateTime>,
    /// Where the latest decision's snapshot came from (`None`: not recorded).
    pub source: Option<Source>,
}

/// Which `engine_actions` rows to list (`Store::list_engine_actions`); `None` matches any.
/// `limit` 0 means `ENGINE_ACTIONS_LIMIT`; it is capped at `ENGINE_LIST_MAX`.
#[derive(Debug, Clone, Default)]
pub struct EngineActionFilter {
    pub repo_path: Option<String>,
    pub number: Option<i64>,
    pub head_sha: Option<String>,
    pub rule: Option<String>,
    pub outcome: Option<ActionOutcome>,
    pub credential: Option<String>,
    pub task_id: Option<Uuid>,
    /// A source word: rows whose origin is it, or whose read paths include it.
    pub source: Option<String>,
    /// Include skipped decisions whose reason is that the PR is already merged or closed.
    /// The Engine page hides these by default; other callers opt in when needed.
    pub include_terminal_skips: bool,
    /// Rows recorded under this idempotency key only.
    pub idempotency_key: Option<String>,
    /// Keyset cursor: only rows strictly after `(first_seen_at, id)` in the list's order
    /// (newest first), i.e. older than it.
    pub before: Option<(OffsetDateTime, Uuid)>,
    pub limit: u32,
}

/// A grouped count of structured reasons in the merge-queue dequeue action ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineDequeueReasonCount {
    pub reason: Option<String>,
    pub count: i64,
}

/// A linked PR head removed from its merge queue at least twice in the requested window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatedDequeue {
    pub task_id: Uuid,
    pub key: PrKey,
    pub head_sha: String,
    pub count: i64,
    pub latest_at: OffsetDateTime,
}

impl EngineActionFilter {
    /// The row cap a backend applies.
    pub fn row_limit(&self) -> i64 {
        i64::from(match self.limit {
            0 => ENGINE_ACTIONS_LIMIT,
            n => n.min(ENGINE_LIST_MAX),
        })
    }
}

/// A mark to store (`Store::put_engine_mark`): something Axle did that the forge cannot
/// give back, keyed by (PR, head, rule).
#[derive(Debug, Clone)]
pub struct EngineMarkWrite<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub rule: &'a str,
    pub detail: &'a serde_json::Value,
    pub now: OffsetDateTime,
}

/// The members `Store::merge_engine_mark` sets: `detail`'s non-null top-level members (none
/// when it is not an object), the same for both backends.
pub fn engine_mark_patch(detail: &serde_json::Value) -> serde_json::Value {
    serde_json::Value::Object(
        detail
            .as_object()
            .map(|o| {
                o.iter()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct EngineMark {
    pub key: PrKey,
    pub head_sha: String,
    pub rule: String,
    pub detail: serde_json::Value,
    pub created_at: OffsetDateTime,
}

/// One comparison to store (`Store::upsert_shadow_diff`).
#[derive(Debug, Clone)]
pub struct ShadowDiffWrite<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub rule: &'a str,
    pub task_id: Option<Uuid>,
    pub verdict: ShadowVerdict,
    pub engine_decision: DecisionKind,
    pub engine_reason: &'a str,
    pub old_reason: &'a str,
    /// The engine's action kind, when it acted.
    pub engine_kind: Option<&'a str>,
    /// The engine action kind matching what the old poller did, when it acted.
    pub old_kind: Option<&'a str>,
    pub engine_action_id: Option<Uuid>,
    pub now: OffsetDateTime,
}

/// The comparison of one (PR, head, rule).
#[derive(Debug, Clone, PartialEq)]
pub struct ShadowDiff {
    pub id: Uuid,
    pub key: PrKey,
    pub head_sha: String,
    pub rule: String,
    pub task_id: Option<Uuid>,
    pub verdict: ShadowVerdict,
    pub engine_decision: DecisionKind,
    pub engine_reason: String,
    pub old_reason: String,
    pub engine_kind: Option<String>,
    pub old_kind: Option<String>,
    pub engine_action_id: Option<Uuid>,
    /// When the engine decided what the diff compares: `first_seen_at` of the decision row
    /// `engine_action_id` names (its first action for the head, else its newest decision).
    /// Read by `Store::list_shadow_diffs` only; `None` once that row is pruned.
    pub decided_at: Option<OffsetDateTime>,
    /// When the comparison was first and last written. A rule pass writes it again each
    /// run, so `last_seen_at` is when it was last compared, not when the engine decided.
    pub first_seen_at: OffsetDateTime,
    pub last_seen_at: OffsetDateTime,
    pub seen_count: i64,
}

/// Which shadow diffs to list (`Store::list_shadow_diffs`); `limit` as in
/// `EngineActionFilter`.
#[derive(Debug, Clone, Default)]
pub struct ShadowDiffFilter {
    pub verdict: Option<ShadowVerdict>,
    pub repo_path: Option<String>,
    /// A rule id; it also matches that rule's sub-comparisons (`<rule>:<part>`, such as
    /// `auto_complete:reopen`).
    pub rule: Option<String>,
    /// List by `(first_seen_at, id)` newest first instead of by `last_seen_at`, for paging:
    /// a rule pass rewrites `last_seen_at`, but never `first_seen_at`.
    pub by_first_seen: bool,
    /// With `by_first_seen`, the keyset cursor: only rows after `(first_seen_at, id)` in
    /// that order.
    pub before: Option<(OffsetDateTime, Uuid)>,
    pub limit: u32,
}

impl ShadowDiffFilter {
    pub fn row_limit(&self) -> i64 {
        i64::from(match self.limit {
            0 => ENGINE_ACTIONS_LIMIT,
            n => n.min(ENGINE_LIST_MAX),
        })
    }
}

stored_word!(
    /// Where a send is. `sending`: claimed and being performed (its lease bounds how long);
    /// `sent`: performed, or seeded by the backfill; `skipped`: nothing to send and nothing to
    /// retry; `failed`: the last attempt failed (`next_attempt_at` says when it may retry).
    SendState {
        Sending => "sending",
        Sent => "sent",
        Skipped => "skipped",
        Failed => "failed",
    }
);

/// One row of the engine's send ledger (`engine_sends`): at most one per `send_key` in a scope,
/// so an action the engine performs is claimed once, whatever retries or restarts follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSend {
    /// The action's idempotency key (`execute::send_key`).
    pub send_key: String,
    pub key: PrKey,
    pub head_sha: String,
    pub rule: String,
    pub action_kind: String,
    pub task_id: Option<Uuid>,
    pub state: SendState,
    pub attempts: i64,
    /// Mirrored from the shared effects queue while this send is leased.
    pub lease_token: Option<Uuid>,
    pub lease_until: Option<OffsetDateTime>,
    pub next_attempt_at: Option<OffsetDateTime>,
    pub error_class: Option<String>,
    pub reason: String,
    /// Seeded from the old poller's state, not performed by the engine.
    pub backfilled: bool,
    pub claimed_at: Option<OffsetDateTime>,
    pub finished_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// A claim on a send (`Store::claim_engine_send`).
#[derive(Debug, Clone)]
pub struct EngineSendClaim<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub rule: &'a str,
    pub action_kind: &'a str,
    pub task_id: Option<Uuid>,
    pub send_key: &'a str,
    /// How long the claim holds before another attempt may take it over.
    pub lease: time::Duration,
    /// Attempts after which a failed send is given up.
    pub max_attempts: i64,
    pub now: OffsetDateTime,
}

impl EngineSendClaim<'_> {
    /// Before #867 an admission refusal permanently finished the send. Only a new
    /// automatic decision for exactly that run may recover it. QueueRequired used
    /// the same class, so match the complete historical reason as well.
    pub(super) fn recovers_admission(&self, send: &EngineSend) -> bool {
        const REFUSED: &str = "failed for good: GitHub did not add the pull request to its merge queue. \
            Nothing was merged; open the PR on GitHub to see what its merge queue needs.";
        const PENDING: &str = "gave up after 3 queue attempts: GitHub is still processing the pull request's merge queue request. \
            Nothing was merged; open the PR on GitHub to see what its merge queue needs.";
        self.rule == "auto_merge"
            && matches!(self.action_kind, "merge_pr" | "merge_stack")
            && self.send_key.starts_with("auto_merge:")
            && !self.send_key.contains(":owner:")
            && self.task_id.is_some()
            && send.task_id == self.task_id
            && send.rule == self.rule
            && send.action_kind == self.action_kind
            && send.key == *self.key
            && send.head_sha == self.head_sha
            && send.send_key == self.send_key
            && !send.backfilled
            && send.state == SendState::Skipped
            && matches!(
                (send.error_class.as_deref(), send.reason.as_str()),
                (Some("queue_refused"), REFUSED) | (Some("queue_pending"), PENDING)
            )
    }
}

/// What a claim got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendClaim {
    /// This caller holds attempt `attempt`. `resumed_from` is the claim time of an earlier
    /// attempt whose lease ran out unfinished (a crash between the action and its record):
    /// the caller must check whether that attempt's effect is already there.
    Claimed {
        attempt: i64,
        lease_token: Uuid,
        resumed_from: Option<OffsetDateTime>,
    },
    /// Sent or skipped already.
    Finished(EngineSend),
    /// Another attempt holds a live lease.
    Busy(EngineSend),
    /// Failed; the next attempt is not due yet.
    Waiting(EngineSend),
    /// Failed `max_attempts` times.
    GaveUp(EngineSend),
}

/// How an attempt ended (`Store::finish_engine_send`); only `Sent`, `Skipped` or `Failed`.
#[derive(Debug, Clone)]
pub struct EngineSendFinish<'a> {
    pub send_key: &'a str,
    pub attempt: i64,
    pub lease_token: Uuid,
    pub state: SendState,
    pub error_class: Option<&'a str>,
    pub reason: &'a str,
    /// For `Failed`: when it may be tried again.
    pub next_attempt_at: Option<OffsetDateTime>,
    /// The attempt does not count toward `max_attempts` (it was deferred, not failed).
    pub refund: bool,
    pub now: OffsetDateTime,
}

/// A send the backfill records as done by the old poller (`Store::seed_engine_send`).
#[derive(Debug, Clone)]
pub struct EngineSendSeed<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub rule: &'a str,
    pub action_kind: &'a str,
    pub task_id: Option<Uuid>,
    pub send_key: &'a str,
    pub reason: &'a str,
    pub now: OffsetDateTime,
}

/// The `rollup_state.domain` that holds the engine's last reconcile pass
/// (`Store::record_engine_pass`); not a rollup, like `SPAN_BACKFILL`.
pub const ENGINE_PASS: &str = "engine_pass";

/// The engine's last reconcile pass and the server that ran it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnginePass {
    pub at: OffsetDateTime,
    /// The server's host name (a pod's name on Kubernetes).
    pub host: String,
    /// Its `AXL_ROLE`: `all` or `worker` (a `web` server never runs the engine).
    pub role: String,
}
