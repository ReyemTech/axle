//! Delivery waits on SQLite (see `store::delivery_waits`). A write transaction is the
//! database's single writer, so the read-then-write steps need no lock of their own.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::delivery::followups::MergedByKind;
use crate::domain::{TaskEvent, TaskId};
use crate::store::{
    DeliveryWait, DeliveryWaitFilter, OpenReady, ReadySeen, ReadyStep, ReadyWaitWrite, StoreError,
    StoreResult, TaskWaitState, WaitChange, WaitKind, WaitOutcome, WaitSample, drops_ready,
    follows_event, merge_outcome, once_per_merge, ready_left, ready_step_for, task_wait_changes,
};

use super::SqliteStore;
use super::common::{ts, uuid_of};

fn kind_of(s: &str) -> StoreResult<WaitKind> {
    WaitKind::parse(s).ok_or_else(|| StoreError::Corrupt(format!("delivery wait kind {s}")))
}

fn wait_from(row: &SqliteRow) -> StoreResult<DeliveryWait> {
    let outcome: Option<String> = row.try_get("outcome")?;
    Ok(DeliveryWait {
        task_id: uuid_of(row.try_get("task_id")?)?,
        kind: kind_of(row.try_get("kind")?)?,
        started_at: ts::dec(row.try_get("started_at")?)?,
        ended_at: row
            .try_get::<Option<String>, _>("ended_at")?
            .as_deref()
            .map(ts::dec)
            .transpose()?,
        outcome: outcome
            .as_deref()
            .map(|o| {
                WaitOutcome::parse(o)
                    .ok_or_else(|| StoreError::Corrupt(format!("delivery wait outcome {o}")))
            })
            .transpose()?,
        repo: row.try_get("repo")?,
        number: row.try_get("number")?,
    })
}

/// Opens a `kind` episode of `task` at `at`, unless one is open.
async fn open(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    kind: WaitKind,
    at: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at, seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5) ON CONFLICT DO NOTHING",
    )
    .bind(in_scope)
    .bind(uuid::Uuid::now_v7().to_string())
    .bind(task.to_string())
    .bind(kind.as_str())
    .bind(ts::enc(at))
    .execute(&mut *c)
    .await?;
    super::task_spans::mirror_waits(c, in_scope, task, kind).await
}

/// Ends `task`'s open `kind` episode at `at` (never before it started).
async fn close(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    kind: WaitKind,
    at: OffsetDateTime,
    outcome: WaitOutcome,
    pr: Option<(&str, i64)>,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE delivery_waits
            SET ended_at = CASE WHEN started_at > ?4 THEN started_at ELSE ?4 END,
                outcome = ?5, repo = ?6, number = ?7
          WHERE scope_id = ?1 AND task_id = ?2 AND kind = ?3 AND ended_at IS NULL",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(kind.as_str())
    .bind(ts::enc(at))
    .bind(outcome.as_str())
    .bind(pr.map(|p| p.0))
    .bind(pr.map(|p| p.1))
    .execute(&mut *c)
    .await?;
    super::task_spans::mirror_waits(c, in_scope, task, kind).await
}

/// Opens or closes `event`'s task's plan and blocked episodes from the task row as the
/// event leaves it (`store::delivery_waits::task_wait_changes`), and ends its open
/// ready-to-merge stretch as broken when the task is no longer `delivering` (`ready_left`).
/// Runs in the event's transaction, after the row was written.
pub(super) async fn follow_task_event(
    c: &mut SqliteConnection,
    in_scope: &str,
    event: &TaskEvent,
) -> StoreResult<()> {
    if !follows_event(event.kind) {
        return Ok(());
    }
    let task = event.task_id;
    if drops_ready(event.kind) {
        close(
            c,
            in_scope,
            task,
            WaitKind::ReadyToMerge,
            event.at,
            WaitOutcome::Dropped,
            None,
        )
        .await?;
    }
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT status, plan_state, waiting_kind FROM tasks WHERE scope_id = ?1 AND id = ?2",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .fetch_optional(&mut *c)
    .await?;
    if ready_left(row.as_ref().map(|r| r.0.as_str())) {
        close(
            c,
            in_scope,
            task,
            WaitKind::ReadyToMerge,
            event.at,
            WaitOutcome::Broken,
            None,
        )
        .await?;
    }
    let open_kinds: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM delivery_waits
          WHERE scope_id = ?1 AND task_id = ?2 AND ended_at IS NULL
            AND kind IN ('plan_approval', 'blocked_on_you')",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .fetch_all(&mut *c)
    .await?;
    let open_kinds = open_kinds
        .iter()
        .map(|k| kind_of(k))
        .collect::<StoreResult<Vec<_>>>()?;
    let state = row.as_ref().map(|(s, p, w)| TaskWaitState {
        status: s,
        plan_state: p,
        waiting_kind: w.as_deref(),
    });
    for change in task_wait_changes(state, &open_kinds) {
        match change {
            WaitChange::Open(kind) => open(c, in_scope, task, kind, event.at).await?,
            WaitChange::Close(kind, outcome) => {
                close(c, in_scope, task, kind, event.at, outcome, None).await?
            }
        }
    }
    Ok(())
}

/// The task a ready-to-merge write is about: the one holding a merged or closed PR while
/// its row is still open, else the write's own.
async fn ready_task(
    c: &mut SqliteConnection,
    in_scope: &str,
    w: &ReadyWaitWrite<'_>,
) -> StoreResult<Option<TaskId>> {
    let Some((repo, number)) = w.seen.pr() else {
        return Ok(w.task);
    };
    let id: Option<String> = sqlx::query_scalar(
        "SELECT task_id FROM task_prs
          WHERE scope_id = ?1 AND repo = ?2 AND number = ?3 AND state = 'open'
          ORDER BY task_id LIMIT 1",
    )
    .bind(in_scope)
    .bind(repo)
    .bind(number)
    .fetch_optional(&mut *c)
    .await?;
    id.as_deref().map(uuid_of).transpose()
}

/// `task`'s status (`None`: gone), its open ready-to-merge episode, and the latest time any
/// of its ready-to-merge episodes was read or ended.
async fn ready_marks(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<(Option<String>, Option<OpenReady>, Option<OffsetDateTime>)> {
    #[allow(clippy::type_complexity)]
    let (status, started, seen, last): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT (SELECT status FROM tasks WHERE scope_id = ?1 AND id = ?2),
                MAX(CASE WHEN ended_at IS NULL THEN started_at END),
                MAX(CASE WHEN ended_at IS NULL THEN COALESCE(seen_at, started_at) END),
                MAX(COALESCE(ended_at, seen_at, started_at))
           FROM delivery_waits WHERE scope_id = ?1 AND task_id = ?2 AND kind = ?3",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(WaitKind::ReadyToMerge.as_str())
    .fetch_one(&mut *c)
    .await?;
    let open = match (started, seen) {
        (Some(s), Some(n)) => Some(OpenReady {
            started_at: ts::dec(&s)?,
            seen_at: ts::dec(&n)?,
        }),
        _ => None,
    };
    Ok((status, open, last.as_deref().map(ts::dec).transpose()?))
}

/// Whether one of `task`'s ready-to-merge episodes already ended by the merge `w` names
/// (`store::once_per_merge`); `false` for any other write.
async fn merge_recorded(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    w: &ReadyWaitWrite<'_>,
) -> StoreResult<bool> {
    let ReadySeen::Merged { repo, number } = w.seen else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM delivery_waits
                         WHERE scope_id = ?1 AND task_id = ?2 AND kind = ?3
                           AND ended_at IS NOT NULL AND repo = ?4 AND number = ?5)",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(WaitKind::ReadyToMerge.as_str())
    .bind(repo)
    .bind(number)
    .fetch_one(&mut *c)
    .await?)
}

impl SqliteStore {
    pub(super) async fn record_ready_wait(&self, w: &ReadyWaitWrite<'_>) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let kind = WaitKind::ReadyToMerge;
        // Most readings change nothing: decide on a read connection first, so they take no
        // write lock, then again in the write transaction.
        {
            let mut c = self.db.read().await?;
            let Some(task) = ready_task(&mut c, in_scope, w).await? else {
                return Ok(false);
            };
            let (status, open_at, last) = ready_marks(&mut c, in_scope, task).await?;
            if ready_step_for(status.as_deref(), open_at, last, w) == ReadyStep::Nothing {
                return Ok(false);
            }
        }
        let mut tx = self.db.write().await?;
        let Some(task) = ready_task(&mut tx, in_scope, w).await? else {
            return Ok(false);
        };
        let (status, open_at, last) = ready_marks(&mut tx, in_scope, task).await?;
        let recorded = merge_recorded(&mut tx, in_scope, task, w).await?;
        match once_per_merge(
            ready_step_for(status.as_deref(), open_at, last, w),
            recorded,
        ) {
            ReadyStep::Nothing => return Ok(false),
            ReadyStep::Open => open(&mut tx, in_scope, task, kind, w.at).await?,
            ReadyStep::Seen => {
                sqlx::query(
                    "UPDATE delivery_waits SET seen_at = ?4
                      WHERE scope_id = ?1 AND task_id = ?2 AND kind = ?3 AND ended_at IS NULL",
                )
                .bind(in_scope)
                .bind(task.to_string())
                .bind(kind.as_str())
                .bind(ts::enc(w.at))
                .execute(&mut *tx)
                .await?;
            }
            ReadyStep::Close {
                at,
                outcome,
                merged,
            } => {
                let (outcome, pr) = match w.seen {
                    ReadySeen::Merged { repo, number } if merged => {
                        let by = super::delivery_merges::axle_kind(&mut tx, in_scope, repo, number)
                            .await?;
                        (
                            merge_outcome(by == MergedByKind::Auto),
                            Some((repo, number)),
                        )
                    }
                    _ => (outcome, None),
                };
                close(&mut tx, in_scope, task, kind, at, outcome, pr).await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn task_delivery_waits(&self, task: TaskId) -> StoreResult<Vec<DeliveryWait>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT task_id, kind, started_at, ended_at, outcome, repo, number
               FROM delivery_waits WHERE scope_id = ?1 AND task_id = ?2
              ORDER BY started_at, kind, id",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(wait_from).collect()
    }

    pub(super) async fn delivery_wait_samples(
        &self,
        filter: &DeliveryWaitFilter,
    ) -> StoreResult<Vec<WaitSample>> {
        let in_scope = self.db.scope();
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT w.kind, w.started_at, w.ended_at
               FROM delivery_waits w
               JOIN tasks t ON t.scope_id = ?1 AND t.id = w.task_id
              WHERE w.scope_id = ?1 AND w.outcome = 'answered'
                -- Every kind, named, so the (scope_id, kind, ended_at) index serves the range.
                AND w.kind IN ('ready_to_merge', 'plan_approval', 'blocked_on_you')
                AND w.ended_at >= ?2 AND w.ended_at < ?3
                AND (?4 IS NULL OR EXISTS (
                     SELECT 1 FROM projects p
                      WHERE p.scope_id = ?1 AND (p.id = ?4 OR p.merged_into = ?4)
                        AND p.id = t.project_id))
              ORDER BY w.ended_at, w.kind",
        )
        .bind(in_scope)
        .bind(ts::enc(filter.since))
        .bind(ts::enc(filter.until))
        .bind(filter.project.map(|p| p.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|(k, s, e)| {
                Ok(WaitSample {
                    kind: kind_of(k)?,
                    started_at: ts::dec(s)?,
                    ended_at: ts::dec(e)?,
                })
            })
            .collect()
    }
}
