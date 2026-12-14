//! Ready-to-merge waits (see `store::delivery_waits`). After the projector writes an open
//! PR's rows, the task's stack is judged with the board badge's own rule
//! (`service::delivery::readiness::merge_readiness`, only for a `delivering` task, as
//! `ui::views::ShipTag::with_readiness` does), at the time it is judged; a merged or closed
//! PR ends the stretch from `DeliveryService::apply_change`, whichever path (the engine, a
//! merge from the task page) moves its row.

use crate::clock::Clock;
use crate::domain::{PrState, TaskId, TaskStatus};
use crate::service::delivery::readiness::{Readiness, merge_readiness};
use crate::store::{BranchSide, PrSnapshot, ReadySeen, ReadyWaitWrite, Store, StoreResult};

/// Records the reading of `task`'s stack as its rows stand now, at the clock's time (the
/// rows are read now, so a reading is never older than an earlier one): Ready opens the
/// stretch, anything in the way ends it. A stack the badge cannot judge yet (Unknown)
/// changes nothing. Whether a step was written.
pub async fn reading(store: &dyn Store, task: TaskId, clock: &dyn Clock) -> StoreResult<bool> {
    let status = store.get_task(task).await?.map(|t| t.status);
    let seen = if status != Some(TaskStatus::Delivering) {
        ReadySeen::NotReady
    } else {
        match merge_readiness(&store.task_prs(&[task]).await?) {
            Readiness::Ready => ReadySeen::Ready,
            Readiness::NotReady(_) => ReadySeen::NotReady,
            Readiness::Unknown => return Ok(false),
        }
    };
    store
        .record_ready_wait(&ReadyWaitWrite {
            task,
            at: clock.now(),
            seen,
        })
        .await
}

/// Ends the ready-to-merge stretch of the task holding `s` (a merged or closed PR, read
/// before its row moves): a merge at its merge time, a close at `now`. Only a row still open
/// moves the stretch, so a PR read merged or closed again changes nothing; so does anything
/// else, or a PR no task holds. Whether a step was written.
pub async fn terminal(
    store: &dyn Store,
    s: &PrSnapshot,
    now: time::OffsetDateTime,
) -> StoreResult<bool> {
    let (seen, at) = match (s.state, s.merged_at) {
        (PrState::Merged, Some(at)) => (
            ReadySeen::Merged {
                repo: &s.repo,
                number: s.number,
            },
            at,
        ),
        (PrState::Closed, _) => (ReadySeen::Closed, now),
        _ => return Ok(false),
    };
    let Some(task) = store
        .prs_by_branch(&s.repo, &s.head_ref, BranchSide::Head)
        .await?
        .into_iter()
        .find(|p| p.number == Some(s.number) && p.state == PrState::Open)
        .map(|p| p.task_id)
    else {
        return Ok(false);
    };
    store
        .record_ready_wait(&ReadyWaitWrite { task, at, seen })
        .await
}
