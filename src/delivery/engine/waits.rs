//! Ready-to-merge waits: after the projector writes a PR's row, the task's stack is judged
//! with the board badge's own rule (`service::delivery::readiness::merge_readiness`, only
//! for a `delivering` task, as `ui::views::ShipTag::with_readiness` does) and the reading
//! is recorded as a `delivery_waits` episode step (see `store::delivery_waits`).

use super::model::{CrState, PrSnapshot};
use super::project::row_repo;
use crate::domain::{Task, TaskStatus};
use crate::service::delivery::readiness::{Readiness, merge_readiness};
use crate::store::{ReadySeen, ReadyWaitWrite, Store, StoreResult};

/// Records what `snap` (a PR of `task`'s stack, just projected) says of the task's wait on
/// the owner's merge: a merge ends the stretch at its merge time; a closed PR drops it; an
/// open PR's reading (taken at the snapshot's time) opens it when the stack is Ready and
/// ends it when anything stands in the way. A stack the badge cannot judge yet (Unknown)
/// changes nothing. Whether a step was written.
pub async fn track(store: &dyn Store, task: &Task, snap: &PrSnapshot) -> StoreResult<bool> {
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
            // The row writes may have moved the task; judge it as it stands now.
            let status = store
                .get_task(task.id)
                .await?
                .map_or(task.status, |t| t.status);
            let seen = if status != TaskStatus::Delivering {
                ReadySeen::NotReady
            } else {
                match merge_readiness(&store.task_prs(&[task.id]).await?) {
                    Readiness::Ready => ReadySeen::Ready,
                    Readiness::NotReady(_) => ReadySeen::NotReady,
                    Readiness::Unknown => return Ok(false),
                }
            };
            (seen, snap.taken_at)
        }
    };
    store
        .record_ready_wait(&ReadyWaitWrite {
            task: task.id,
            at,
            seen,
        })
        .await
}
