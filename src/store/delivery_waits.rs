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
    /// PR `repo`#`number` of the stack closed unmerged.
    Closed { repo: &'a str, number: i64 },
    /// PR `repo`#`number` of the stack merged (at the write's `at`, its merge time).
    Merged { repo: &'a str, number: i64 },
}

impl ReadySeen<'_> {
    /// The PR a merge or close names.
    pub fn pr(&self) -> Option<(&str, i64)> {
        match *self {
            Self::Merged { repo, number } | Self::Closed { repo, number } => Some((repo, number)),
            _ => None,
        }
    }
}

/// A ready-to-merge reading taken at `at` (when the stack was judged; a merge's time for
/// `Merged`). `task` is the task whose stack was read (`Ready`, `NotReady`; nothing is
/// written without it). A merge or close names its PR instead: the store finds the task
/// holding it while its row is still open, in the write's transaction, so a PR whose row
/// already says merged or closed changes nothing.
#[derive(Debug, Clone, Copy)]
pub struct ReadyWaitWrite<'a> {
    pub task: Option<TaskId>,
    pub at: OffsetDateTime,
    pub seen: ReadySeen<'a>,
}

/// What a ready-to-merge reading does to the task's episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyStep {
    Nothing,
    /// Open an episode at the reading's time.
    Open,
    /// The open episode is still Ready: note the reading's time (`seen_at`), so an older
    /// reading that arrives later cannot end it.
    Seen,
    /// End the open episode at this time; `merged`: by a merge (the backend decides between
    /// `Answered` and `AutoMerged`), else with `outcome`.
    Close {
        at: OffsetDateTime,
        outcome: WaitOutcome,
        merged: bool,
    },
}

/// The open ready-to-merge episode: when it started and its latest Ready reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenReady {
    pub started_at: OffsetDateTime,
    pub seen_at: OffsetDateTime,
}

/// The step for `w`, given the open episode (`open`) and the latest time any of the task's
/// ready episodes was read or ended (`last`). A reading older than the latest one is stale
/// and changes nothing, as an older snapshot is ignored; a merge is compared with the
/// stretch's start, since it ends the stretch at its own time however late it is read.
pub fn ready_step(
    open: Option<OpenReady>,
    last: Option<OffsetDateTime>,
    w: &ReadyWaitWrite<'_>,
) -> ReadyStep {
    match (w.seen, open) {
        (ReadySeen::Ready, None) if last.is_none_or(|l| w.at >= l) => ReadyStep::Open,
        (ReadySeen::Ready, Some(o)) if w.at > o.seen_at => ReadyStep::Seen,
        (ReadySeen::NotReady, Some(o)) if w.at >= o.seen_at => ReadyStep::Close {
            at: w.at,
            outcome: WaitOutcome::Broken,
            merged: false,
        },
        (ReadySeen::Closed { .. }, Some(o)) if w.at >= o.seen_at => ReadyStep::Close {
            at: w.at,
            outcome: WaitOutcome::Dropped,
            merged: false,
        },
        // A merge ends the stretch at its merge time, however late it is read, never
        // before it began (a merge GitHub made just before the stretch's first reading).
        // Only a PR whose row is still open gets here (`ReadyWaitWrite`), so a merge read
        // again never ends a later stretch.
        (ReadySeen::Merged { .. }, Some(o)) => ReadyStep::Close {
            at: w.at.max(o.started_at),
            outcome: WaitOutcome::Answered,
            merged: true,
        },
        _ => ReadyStep::Nothing,
    }
}

/// `ready_step` for a task whose status is `status` (`None`: the task is gone). Only a
/// `delivering` task waits on the owner's merge: for any other, a Ready reading opens or
/// extends nothing, and whatever would end the open stretch (a merge, a later Ready reading
/// included) ends it as broken, never a sample. Task events end it first
/// (`ready_left`); this guards a stretch they could not see.
pub fn ready_step_for(
    status: Option<&str>,
    open: Option<OpenReady>,
    last: Option<OffsetDateTime>,
    w: &ReadyWaitWrite<'_>,
) -> ReadyStep {
    let step = ready_step(open, last, w);
    if status == Some("delivering") {
        return step;
    }
    match (step, open) {
        (ReadyStep::Close { at, .. }, _) => ReadyStep::Close {
            at,
            outcome: WaitOutcome::Broken,
            merged: false,
        },
        (ReadyStep::Seen, Some(_)) => ReadyStep::Close {
            at: w.at,
            outcome: WaitOutcome::Broken,
            merged: false,
        },
        _ => ReadyStep::Nothing,
    }
}

/// `step` once the store knows whether a ready-to-merge episode of the task already ended
/// by this same merge (`recorded`: one names the PR, `DeliveryWait::repo`/`number`). The
/// terminal write runs before the PR row moves and is not in its transaction, so a row
/// update that failed after it leaves the row open, and the merge is read and written
/// again: that retry never counts a second sample. A stretch a reading opened in between
/// ends as broken.
pub fn once_per_merge(step: ReadyStep, recorded: bool) -> ReadyStep {
    match step {
        ReadyStep::Close {
            at, merged: true, ..
        } if recorded => ReadyStep::Close {
            at,
            outcome: WaitOutcome::Broken,
            merged: false,
        },
        other => other,
    }
}

/// Whether a task row with `status` (`None`: gone) as an event leaves it ends its open
/// ready-to-merge stretch: the task left `delivering` (cancelled, reopened to `claimed`,
/// done without a merge), so the owner is no longer waited on; the stretch ends broken.
pub fn ready_left(status: Option<&str>) -> bool {
    status != Some("delivering")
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
/// blocked episodes follow it, or changes its PR stack (a link, unlink or relink), which drops
/// an open ready-to-merge stretch (`drops_ready`). Other events leave them alone.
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
            | K::PrLinked
            | K::PrUnlinked
            | K::PrRelinked
    )
}

/// Whether an event of `kind` drops the task's open ready-to-merge stretch: a PR joined or
/// left the stack, so the stretch the board showed is not the one a later merge ends (a
/// PR linked to a delivering stack is not judged yet; the next reading opens a new one).
pub fn drops_ready(kind: TaskEventKind) -> bool {
    matches!(
        kind,
        TaskEventKind::PrLinked | TaskEventKind::PrUnlinked | TaskEventKind::PrRelinked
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
            task: Some(TaskId::from(Uuid::nil())),
            at: T0 + time::Duration::minutes(min),
            seen,
        }
    }

    #[test]
    fn a_merge_is_answered_once() {
        let answered = ReadyStep::Close {
            at: T0,
            outcome: WaitOutcome::Answered,
            merged: true,
        };
        assert_eq!(once_per_merge(answered, false), answered);
        assert_eq!(
            once_per_merge(answered, true),
            ReadyStep::Close {
                at: T0,
                outcome: WaitOutcome::Broken,
                merged: false,
            }
        );
        assert_eq!(once_per_merge(ReadyStep::Open, true), ReadyStep::Open);
    }

    #[test]
    fn a_task_not_delivering_waits_for_nothing() {
        let m = ReadySeen::Merged {
            repo: "acme/web",
            number: 1,
        };
        let at = |min: i64| T0 + time::Duration::minutes(min);
        let open = Some(OpenReady {
            started_at: T0,
            seen_at: T0,
        });
        let broken = |min: i64| ReadyStep::Close {
            at: at(min),
            outcome: WaitOutcome::Broken,
            merged: false,
        };
        let delivering = Some("delivering");
        assert_eq!(
            ready_step_for(delivering, open, Some(T0), &w(m, 5)),
            ReadyStep::Close {
                at: at(5),
                outcome: WaitOutcome::Answered,
                merged: true,
            }
        );
        for status in [Some("claimed"), Some("cancelled"), Some("done"), None] {
            assert_eq!(
                ready_step_for(status, None, None, &w(ReadySeen::Ready, 0)),
                ReadyStep::Nothing
            );
            assert_eq!(
                ready_step_for(status, open, Some(T0), &w(ReadySeen::Ready, 5)),
                broken(5)
            );
            assert_eq!(ready_step_for(status, open, Some(T0), &w(m, 5)), broken(5));
            assert_eq!(
                ready_step_for(status, None, None, &w(m, 5)),
                ReadyStep::Nothing
            );
        }
        assert!(ready_left(Some("claimed")) && ready_left(None));
        assert!(!ready_left(Some("delivering")));
    }

    #[test]
    fn ready_steps() {
        let m = ReadySeen::Merged {
            repo: "acme/web",
            number: 1,
        };
        let at = |min: i64| T0 + time::Duration::minutes(min);
        let open = |started: i64, seen: i64| {
            Some(OpenReady {
                started_at: at(started),
                seen_at: at(seen),
            })
        };
        let close = |min: i64, outcome, merged| ReadyStep::Close {
            at: at(min),
            outcome,
            merged,
        };
        assert_eq!(
            ready_step(None, None, &w(ReadySeen::Ready, 0)),
            ReadyStep::Open
        );
        // Still Ready: the newer reading is noted; an older or equal one is not.
        assert_eq!(
            ready_step(open(0, 0), Some(T0), &w(ReadySeen::Ready, 5)),
            ReadyStep::Seen
        );
        assert_eq!(
            ready_step(open(0, 10), Some(at(10)), &w(ReadySeen::Ready, 5)),
            ReadyStep::Nothing
        );
        // A stale Ready behind the last episode: nothing.
        assert_eq!(
            ready_step(None, Some(at(10)), &w(ReadySeen::Ready, 5)),
            ReadyStep::Nothing
        );
        assert_eq!(
            ready_step(open(0, 0), Some(T0), &w(ReadySeen::NotReady, 5)),
            close(5, WaitOutcome::Broken, false)
        );
        // Not ready read before the latest Ready reading: stale.
        assert_eq!(
            ready_step(open(0, 10), Some(at(10)), &w(ReadySeen::NotReady, 5)),
            ReadyStep::Nothing
        );
        assert_eq!(
            ready_step(None, None, &w(ReadySeen::NotReady, 5)),
            ReadyStep::Nothing
        );
        // A merge ends at its time, even before the latest Ready reading, never before the
        // stretch began.
        assert_eq!(
            ready_step(open(0, 10), Some(at(10)), &w(m, 5)),
            close(5, WaitOutcome::Answered, true)
        );
        assert_eq!(
            ready_step(open(10, 10), Some(at(10)), &w(m, 5)),
            close(10, WaitOutcome::Answered, true)
        );
        assert_eq!(ready_step(None, None, &w(m, 5)), ReadyStep::Nothing);
        assert_eq!(
            ready_step(
                open(0, 0),
                Some(T0),
                &w(
                    ReadySeen::Closed {
                        repo: "acme/web",
                        number: 1
                    },
                    1
                )
            ),
            close(1, WaitOutcome::Dropped, false)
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
