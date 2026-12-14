//! Ready-to-merge waits (see `store::delivery_waits`). After the projector writes an open
//! PR's rows, the task's stack is judged with the board badge's own rule
//! (`service::delivery::readiness::merge_readiness`, only for a `delivering` task, as
//! `ui::views::ShipTag::with_readiness` does), at the time it is judged; a merged or closed
//! PR ends the stretch from `DeliveryService::apply_change`, whichever path (the engine, a
//! merge from the task page) moves its row.

use std::sync::LazyLock;

use tokio::sync::Mutex;

use crate::clock::Clock;
use crate::domain::{PrState, TaskId, TaskStatus};
use crate::service::delivery::readiness::{Readiness, merge_readiness};
use crate::store::{PrSnapshot, ReadySeen, ReadyWaitWrite, Store, StoreResult};

/// Serialises ready-to-merge steps: a reading's rows are read, judged, and the reading
/// dated and written under it, and a merged or closed PR's step and its row update
/// (`DeliveryService::apply_change`) run under it too. So a reading written later is never
/// older than one written before it, and none is judged on a row a merge is moving. The
/// server runs as a single replica, so in-process is enough.
static STEPS: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Holds the ready-to-merge step lock (see `STEPS`).
pub async fn lock() -> tokio::sync::MutexGuard<'static, ()> {
    STEPS.lock().await
}

/// Records the reading of `task`'s stack as its rows stand now, dated by the clock: Ready
/// opens the stretch, anything in the way (or no open PR left) ends it. A stack the badge
/// cannot judge yet (Unknown: a PR not read yet) changes nothing. Whether a step was written.
pub async fn reading(store: &dyn Store, task: TaskId, clock: &dyn Clock) -> StoreResult<bool> {
    let _held = lock().await;
    let status = store.get_task(task).await?.map(|t| t.status);
    let stack = store.task_prs(&[task]).await?;
    let any_open = stack
        .iter()
        .any(|p| p.state == PrState::Open && p.merged_at.is_none());
    let seen = if status != Some(TaskStatus::Delivering) || !any_open {
        ReadySeen::NotReady
    } else {
        match merge_readiness(&stack) {
            Readiness::Ready => ReadySeen::Ready,
            Readiness::NotReady(_) => ReadySeen::NotReady,
            Readiness::Unknown => return Ok(false),
        }
    };
    store
        .record_ready_wait(&ReadyWaitWrite {
            task: Some(task),
            at: clock.now(),
            seen,
        })
        .await
}

/// Ends the ready-to-merge stretch of the task holding `s` (a merged or closed PR, read
/// before its row moves; the caller holds `lock` through the row update): a merge at its merge time, a close at `now`. The store finds the
/// task by the PR's repo and number while its row is still open, so a PR read merged or
/// closed again changes nothing; so does anything else, or a PR no task holds. Whether a
/// step was written.
pub async fn terminal(
    store: &dyn Store,
    s: &PrSnapshot,
    now: time::OffsetDateTime,
) -> StoreResult<bool> {
    let pr = (s.repo.as_str(), s.number);
    let (seen, at) = match (s.state, s.merged_at) {
        (PrState::Merged, Some(at)) => (
            ReadySeen::Merged {
                repo: pr.0,
                number: pr.1,
            },
            at,
        ),
        (PrState::Closed, _) => (
            ReadySeen::Closed {
                repo: pr.0,
                number: pr.1,
            },
            now,
        ),
        _ => return Ok(false),
    };
    store
        .record_ready_wait(&ReadyWaitWrite {
            task: None,
            at,
            seen,
        })
        .await
}
