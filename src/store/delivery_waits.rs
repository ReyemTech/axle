//! The `delivery_waits` area: episodes of a task waiting on the owner, the facts behind
//! "time waiting for you" (docs/process-metrics.md). Both backends share the rules here.
//!
//! - **Ready to merge:** the delivery engine judges the task's PR stack after each PR it
//!   projects, with the board badge's own rule (`service::delivery::readiness`), and calls
//!   `record_ready_wait`. Ready opens an episode; Not ready (a push, red CI, conflicts, the
//!   task leaving `delivering`) ends it without a sample, so only the last unbroken Ready
//!   stretch before the merge counts; the merge ends it as a sample unless Axle merged it.
//! - **Plan approval / blocked on you:** every task event that can move a task's status,
//!   plan or wait runs `task_wait_changes` on the task row as the event leaves it, in the
//!   event's transaction (`insert_event`).
//! - **Readers:** `delivery_wait_samples` (the answered episodes that ended in a window) and
//!   `task_delivery_waits` (one task's episodes, for tests and support).

use time::OffsetDateTime;

use crate::domain::{ProjectId, TaskEventKind, TaskId};

/// What a task waits on the owner for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    ReadyToMerge,
    PlanApproval,
    BlockedOnYou,
}

impl WaitKind {
    pub const ALL: [WaitKind; 3] = [
        WaitKind::ReadyToMerge,
        WaitKind::PlanApproval,
        WaitKind::BlockedOnYou,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadyToMerge => "ready_to_merge",
            Self::PlanApproval => "plan_approval",
            Self::BlockedOnYou => "blocked_on_you",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The page's words for it.
    pub fn label(self) -> &'static str {
        match self {
            Self::ReadyToMerge => "Ready to merge",
            Self::PlanApproval => "Plan approval",
            Self::BlockedOnYou => "Blocked on you",
        }
    }
}

/// How an episode ended. Only `Answered` is a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The owner merged, approved, asked for changes or unblocked.
    Answered,
    /// The Ready stretch was broken (a push, red CI, conflicts, the task left `delivering`).
    Broken,
    /// Axle's auto-merge merged it: nobody waited on the owner.
    AutoMerged,
    /// The PR closed unmerged, or the task or plan went away unanswered.
    Dropped,
}

impl WaitOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Broken => "broken",
            Self::AutoMerged => "auto_merged",
            Self::Dropped => "dropped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            Self::Answered,
            Self::Broken,
            Self::AutoMerged,
            Self::Dropped,
        ]
        .into_iter()
        .find(|o| o.as_str() == s)
    }
}

/// What one projection read of a task's PR stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadySeen<'a> {
    /// The badge would say Ready to merge.
    Ready,
    /// Something stands in the way, or the task is not `delivering`.
    NotReady,
    /// The PR closed unmerged.
    Closed,
    /// PR `repo`#`number` of the stack merged (at the write's `at`, its merge time).
    Merged { repo: &'a str, number: i64 },
}

/// A ready-to-merge reading of `task`'s stack taken at `at` (the snapshot's time; a merge's
/// time for `Merged`).
#[derive(Debug, Clone, Copy)]
pub struct ReadyWaitWrite<'a> {
    pub task: TaskId,
    pub at: OffsetDateTime,
    pub seen: ReadySeen<'a>,
}

/// What a ready-to-merge reading does to the task's episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyStep {
    Nothing,
    /// Open an episode at the reading's time.
    Open,
    /// End the open episode at this time; `merged`: by a merge (the backend decides between
    /// `Answered` and `AutoMerged`), else with `outcome`.
    Close {
        at: OffsetDateTime,
        outcome: WaitOutcome,
        merged: bool,
    },
}

/// The step for `w`, given the open episode's start (`open`) and the latest time any of the
/// task's ready episodes started or ended (`last`). A reading older than either is stale
/// and changes nothing, as an older snapshot is ignored.
pub fn ready_step(
    open: Option<OffsetDateTime>,
    last: Option<OffsetDateTime>,
    w: &ReadyWaitWrite<'_>,
) -> ReadyStep {
    match (w.seen, open) {
        (ReadySeen::Ready, None) if last.is_none_or(|l| w.at >= l) => ReadyStep::Open,
        (ReadySeen::NotReady, Some(s)) if w.at >= s => ReadyStep::Close {
            at: w.at,
            outcome: WaitOutcome::Broken,
            merged: false,
        },
        (ReadySeen::Closed, Some(s)) if w.at >= s => ReadyStep::Close {
            at: w.at,
            outcome: WaitOutcome::Dropped,
            merged: false,
        },
        // A merge ends the stretch at its merge time, however late it is read. A merge from
        // before the stretch began (another PR of the stack, projected again) is not this
        // stretch's end.
        (ReadySeen::Merged { .. }, Some(s)) if w.at >= s => ReadyStep::Close {
            at: w.at,
            outcome: WaitOutcome::Answered,
            merged: true,
        },
        _ => ReadyStep::Nothing,
    }
}

/// The merge outcome: `AutoMerged` when Axle's own records say its auto-merge merged it
/// (`store::delivery_merges::axle_merged_by`), else `Answered`.
pub fn merge_outcome(auto: bool) -> WaitOutcome {
    if auto {
        WaitOutcome::AutoMerged
    } else {
        WaitOutcome::Answered
    }
}

/// Whether an event of `kind` can move a task's status, plan or wait, so the plan and
/// blocked episodes follow it. Other events leave them alone.
pub fn follows_event(kind: TaskEventKind) -> bool {
    use TaskEventKind as K;
    matches!(
        kind,
        K::Created
            | K::Claimed
            | K::Released
            | K::Blocked
            | K::BlockUpdated
            | K::Unblocked
            | K::Review
            | K::Done
            | K::Cancelled
            | K::LeaseExpiredTakeover
            | K::ForceReleased
            | K::ChildrenComplete
            | K::PlanSubmitted
            | K::PlanApproved
            | K::PlanChangesRequested
            | K::Reopened
            | K::Queued
            | K::RequestApproved
            | K::RequestDeclined
            | K::Delivered
    )
}

/// A task row as an event leaves it: `status`, `plan_state` and `waiting_kind` as stored.
#[derive(Debug, Clone, Copy)]
pub struct TaskWaitState<'a> {
    pub status: &'a str,
    pub plan_state: &'a str,
    pub waiting_kind: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitChange {
    Open(WaitKind),
    Close(WaitKind, WaitOutcome),
}

/// The plan and blocked episodes to open or close for a task in `state` (`None`: the task
/// is gone), given the kinds it has open. A plan waits while it is `submitted` on a task that
/// is not `done` or `cancelled`; it is answered when it leaves for `approved` or
/// `changes_requested`, else dropped. A block waits while the task is `blocked` waiting on
/// the human; any way out of it (unblocked, a wait moved elsewhere, cancelled) answers it.
pub fn task_wait_changes(state: Option<TaskWaitState<'_>>, open: &[WaitKind]) -> Vec<WaitChange> {
    let ended = state.is_none_or(|s| matches!(s.status, "done" | "cancelled"));
    let plan_waits = state.is_some_and(|s| s.plan_state == "submitted") && !ended;
    let plan_answered =
        state.is_some_and(|s| matches!(s.plan_state, "approved" | "changes_requested"));
    let block_waits =
        state.is_some_and(|s| s.status == "blocked" && s.waiting_kind == Some("human"));
    let mut out = Vec::new();
    let mut step =
        |kind: WaitKind, waits: bool, outcome: WaitOutcome| match (waits, open.contains(&kind)) {
            (true, false) => out.push(WaitChange::Open(kind)),
            (false, true) => out.push(WaitChange::Close(kind, outcome)),
            _ => {}
        };
    step(
        WaitKind::PlanApproval,
        plan_waits,
        if plan_answered {
            WaitOutcome::Answered
        } else {
            WaitOutcome::Dropped
        },
    );
    step(WaitKind::BlockedOnYou, block_waits, WaitOutcome::Answered);
    out
}

/// One stored episode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryWait {
    pub task_id: TaskId,
    pub kind: WaitKind,
    pub started_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
    pub outcome: Option<WaitOutcome>,
    /// The PR whose merge ended a ready-to-merge episode.
    pub repo: Option<String>,
    pub number: Option<i64>,
}

/// Which samples `delivery_wait_samples` reads: answered episodes that ended in
/// `[since, until)`, of tasks in `project` (or a project merged into it) when set.
#[derive(Debug, Clone, Copy)]
pub struct DeliveryWaitFilter {
    pub project: Option<ProjectId>,
    pub since: OffsetDateTime,
    pub until: OffsetDateTime,
}

/// One answered episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitSample {
    pub kind: WaitKind,
    pub started_at: OffsetDateTime,
    pub ended_at: OffsetDateTime,
}

impl WaitSample {
    pub fn seconds(&self) -> i64 {
        (self.ended_at - self.started_at).whole_seconds().max(0)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;
    use uuid::Uuid;

    use super::*;

    const T0: OffsetDateTime = datetime!(2026-12-14 10:00 UTC);

    fn w(seen: ReadySeen<'_>, min: i64) -> ReadyWaitWrite<'_> {
        ReadyWaitWrite {
            task: TaskId::from(Uuid::nil()),
            at: T0 + time::Duration::minutes(min),
            seen,
        }
    }

    #[test]
    fn ready_steps() {
        let m = ReadySeen::Merged {
            repo: "acme/web",
            number: 1,
        };
        assert_eq!(
            ready_step(None, None, &w(ReadySeen::Ready, 0)),
            ReadyStep::Open
        );
        // Already open: nothing.
        assert_eq!(
            ready_step(Some(T0), Some(T0), &w(ReadySeen::Ready, 5)),
            ReadyStep::Nothing
        );
        // A stale Ready behind the last episode: nothing.
        let later = T0 + time::Duration::minutes(10);
        assert_eq!(
            ready_step(None, Some(later), &w(ReadySeen::Ready, 5)),
            ReadyStep::Nothing
        );
        assert_eq!(
            ready_step(Some(T0), Some(T0), &w(ReadySeen::NotReady, 5)),
            ReadyStep::Close {
                at: T0 + time::Duration::minutes(5),
                outcome: WaitOutcome::Broken,
                merged: false
            }
        );
        // Not ready read before the stretch began: stale.
        assert_eq!(
            ready_step(Some(later), Some(later), &w(ReadySeen::NotReady, 5)),
            ReadyStep::Nothing
        );
        assert_eq!(
            ready_step(None, None, &w(ReadySeen::NotReady, 5)),
            ReadyStep::Nothing
        );
        // A merge ends at its time; one from before the stretch began is not its end.
        assert_eq!(
            ready_step(Some(T0), Some(T0), &w(m, 5)),
            ReadyStep::Close {
                at: T0 + time::Duration::minutes(5),
                outcome: WaitOutcome::Answered,
                merged: true
            }
        );
        assert_eq!(
            ready_step(Some(later), Some(later), &w(m, 5)),
            ReadyStep::Nothing
        );
        assert_eq!(ready_step(None, None, &w(m, 5)), ReadyStep::Nothing);
        assert_eq!(
            ready_step(Some(T0), Some(T0), &w(ReadySeen::Closed, 1)),
            ReadyStep::Close {
                at: T0 + time::Duration::minutes(1),
                outcome: WaitOutcome::Dropped,
                merged: false
            }
        );
    }

    fn st<'a>(status: &'a str, plan: &'a str, waiting: Option<&'a str>) -> TaskWaitState<'a> {
        TaskWaitState {
            status,
            plan_state: plan,
            waiting_kind: waiting,
        }
    }

    #[test]
    fn task_changes() {
        use WaitChange::*;
        use WaitKind::*;
        assert_eq!(
            task_wait_changes(Some(st("planning", "submitted", None)), &[]),
            vec![Open(PlanApproval)]
        );
        assert_eq!(
            task_wait_changes(Some(st("planning", "submitted", None)), &[PlanApproval]),
            vec![]
        );
        assert_eq!(
            task_wait_changes(Some(st("claimed", "approved", None)), &[PlanApproval]),
            vec![Close(PlanApproval, WaitOutcome::Answered)]
        );
        assert_eq!(
            task_wait_changes(
                Some(st("planning", "changes_requested", None)),
                &[PlanApproval]
            ),
            vec![Close(PlanApproval, WaitOutcome::Answered)]
        );
        assert_eq!(
            task_wait_changes(Some(st("cancelled", "submitted", None)), &[PlanApproval]),
            vec![Close(PlanApproval, WaitOutcome::Dropped)]
        );
        assert_eq!(
            task_wait_changes(Some(st("blocked", "none", Some("human"))), &[]),
            vec![Open(BlockedOnYou)]
        );
        assert_eq!(
            task_wait_changes(Some(st("blocked", "none", Some("task"))), &[BlockedOnYou]),
            vec![Close(BlockedOnYou, WaitOutcome::Answered)]
        );
        assert_eq!(
            task_wait_changes(Some(st("claimed", "none", None)), &[BlockedOnYou]),
            vec![Close(BlockedOnYou, WaitOutcome::Answered)]
        );
        assert_eq!(
            task_wait_changes(None, &[BlockedOnYou, PlanApproval]),
            vec![
                Close(PlanApproval, WaitOutcome::Dropped),
                Close(BlockedOnYou, WaitOutcome::Answered)
            ]
        );
    }
}
