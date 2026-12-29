//! The `velocity` area: the reads behind velocity and feature flow on the metrics page
//! (docs/process-metrics.md), and the merge-queue history they read. Every read is bounded
//! by a `DeliveryMergeFilter` (a project or all, `[since, until)`), goes through an index
//! and calls no forge; `service::velocity` builds the report from them.
//!
//! - **Merges** (`velocity_merges`): the non-release `delivery_merges` in the window, with
//!   their title (the conventional type), size and opened time. A project matches as
//!   `delivery_merge_outcomes` does.
//! - **Features** (`feature_flow`): top-level tasks done in the window with at least one PR
//!   in their tree (the task and every descendant), with the tree's first claim, its steps
//!   (descendants not cancelled) and every span of the tree.
//! - **WIP** (`wip_spans`): the `agent` spans of kind `work`, `blocked`, `review` and
//!   `delivering`, and the owner's `blocked_on_you` waits, that overlap the window.
//! - **Releases** (`release_cadence`): the versions released in the window and the
//!   merged-to-released lag of each task released in it.
//! - **Merge queue** (`merge_queue_events`): the stored queue events in the window.
//!
//! **Merge-queue writer** (`record_merge_queue_event`): the GitHub webhook writes a
//! `formed`, `merged` or `invalidated` event per `merge_group` payload, keyed by the group's
//! head commit; the delivery engine writes a `dequeued` event the first time a read shows a
//! removal, keyed by the group the removal names (else the removal's id), so the group
//! webhook's own `dequeued` and the read's land in one row, the read's reason kept.

use time::OffsetDateTime;

use crate::domain::{ProjectId, TaskId};
use crate::store::{FlowSample, TaskSpan};

/// One merged PR (`Store::velocity_merges`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VelocityMerge {
    pub project_id: Option<ProjectId>,
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub merged_at: OffsetDateTime,
    /// `None`: not recorded (merged before Axle kept it and its snapshot was pruned).
    pub opened_at: Option<OffsetDateTime>,
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
}

/// One feature (`Store::feature_flow`): a top-level task done in the window with a PR in
/// its tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureFlow {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub title: String,
    /// The first claim of any task in the tree; `None`: never claimed.
    pub started_at: Option<OffsetDateTime>,
    pub done_at: OffsetDateTime,
    /// Descendants that were not cancelled.
    pub steps: i64,
    /// Every span of every task in the tree, by start.
    pub spans: Vec<TaskSpan>,
}

/// One release (`ReleaseCadence::versions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedVersion {
    pub project_id: ProjectId,
    pub version: String,
    pub released_at: OffsetDateTime,
}

/// What `Store::release_cadence` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseCadence {
    /// The versions released in the window, oldest first.
    pub versions: Vec<ReleasedVersion>,
    /// Each task released in the window: from merged to released.
    pub lags: Vec<FlowSample>,
}

/// A merge-queue event's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MergeQueueEventKind {
    /// A merge group formed: its checks were requested.
    Formed,
    Merged,
    /// The PR left the queue without merging.
    Dequeued,
    /// A group was destroyed and its members queued again.
    Invalidated,
}

impl MergeQueueEventKind {
    pub const ALL: [Self; 4] = [
        Self::Formed,
        Self::Merged,
        Self::Dequeued,
        Self::Invalidated,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Formed => "formed",
            Self::Merged => "merged",
            Self::Dequeued => "dequeued",
            Self::Invalidated => "invalidated",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// A merge-queue event to record once by `dedupe_key`.
#[derive(Debug, Clone, Copy)]
pub struct MergeQueueEventWrite<'a> {
    /// `owner/name`, lowercase, as `task_prs.repo`.
    pub repo: &'a str,
    pub number: i64,
    pub kind: MergeQueueEventKind,
    /// The forge's reason (third-party text); a later write with one fills a stored `None`.
    pub reason: Option<&'a str>,
    pub head: Option<&'a str>,
    pub at: OffsetDateTime,
    pub dedupe_key: &'a str,
}

/// A stored merge-queue event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeQueueEvent {
    pub project_id: Option<ProjectId>,
    pub repo: String,
    pub number: i64,
    pub kind: MergeQueueEventKind,
    pub reason: Option<String>,
    pub head: Option<String>,
    pub at: OffsetDateTime,
}

/// The key of a merge group's event: one per group head and kind. A dequeue keys on the
/// group too, so the webhook's and the read's are one row.
pub fn queue_group_key(repo: &str, head: &str, kind: MergeQueueEventKind) -> String {
    format!("{repo}@{}:{}", head.to_ascii_lowercase(), kind.as_str())
}

/// The key of a removal a read saw that names no group: the forge's removal id.
pub fn queue_removal_key(repo: &str, number: i64, removal: &str) -> String {
    format!("{repo}#{number}:removal:{removal}")
}

/// The span kinds `wip_spans` reads, by lane.
pub const WIP_AGENT_KINDS: [&str; 4] = ["work", "blocked", "review", "delivering"];
/// The owner wait `wip_spans` reads as blocked.
pub const WIP_OWNER_KIND: &str = "blocked_on_you";
