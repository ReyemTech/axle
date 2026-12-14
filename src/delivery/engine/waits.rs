//! Ready-to-merge waits: after the projector writes an open PR's rows, the task's stack is
//! judged with the board badge's own rule (`service::delivery::readiness::merge_readiness`,
//! only for a `delivering` task, as `ui::views::ShipTag::with_readiness` does); a merged or
//! closed PR's step is taken before its row moves. Each reading is recorded as a
//! `delivery_waits` episode step (see `store::delivery_waits`).

use super::model::{CrState, PrSnapshot};
use super::project::row_repo;
use crate::domain::{TaskId, TaskStatus};
use crate::service::delivery::readiness::{Readiness, merge_readiness};
use crate::store::{BranchSide, ReadySeen, ReadyWaitWrite, Store, StoreResult};

/// The task holding `snap`'s PR, read before the projector writes its row.
pub async fn holder(store: &dyn Store, snap: &PrSnapshot) -> StoreResult<Option<TaskId>> {
    let c = &snap.change;
    Ok(store
        .prs_by_branch(
            &row_repo(&snap.repo.path),
            &c.source_branch,
            BranchSide::Head,
        )
        .await?
        .into_iter()
        .find(|p| p.number == Some(c.number))
        .map(|p| p.task_id))
}

/// Records what `snap` (a PR of `task`'s stack) says of the task's wait on
/// the owner's merge: a merge ends the stretch at its merge time; a closed PR drops it; an
/// open PR's reading (taken at the snapshot's time) opens it when the stack is Ready and
/// ends it when anything stands in the way. A stack the badge cannot judge yet (Unknown)
/// changes nothing. Whether a step was written.
pub async fn track(store: &dyn Store, task: TaskId, snap: &PrSnapshot) -> StoreResult<bool> {
    let c = &snap.change;
    let repo = row_repo(&snap.repo.path);
    let (seen, at) = match c.state {
        CrState::Merged => {
            let Some(at) = c.merged_at else {
                return Ok(false);
            };
            (
                ReadySeen::Merged {
                    repo: &repo,
                    number: c.number,
                },
                at,
            )
        }
        CrState::Closed => (ReadySeen::Closed, snap.taken_at),
        CrState::Open => {
            // The task as it stands now: the row writes may have moved it.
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
            (seen, snap.taken_at)
        }
    };
    store
        .record_ready_wait(&ReadyWaitWrite { task, at, seen })
        .await
}
