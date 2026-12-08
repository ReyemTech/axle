//! Autonomy's reads: progress and re-arm marks, and the open tasks it may route.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{AgentId, ProjectId, Task, TaskId};
use crate::store::{AutonomyBlock, AutonomyMarks, StoreResult, TransitionRequest, Transitioned};

use super::PostgresStore;
use super::common::{begin, is_subtask, task_from, task_lock, task_locked, transition_in};

impl PostgresStore {
    pub(super) async fn autonomy_marks(
        &self,
        task: TaskId,
        owner: AgentId,
    ) -> StoreResult<AutonomyMarks> {
        marks_in(&mut *self.db.read().await?, task, owner).await
    }

    pub(super) async fn block_for_autonomy(
        &self,
        guard: &AutonomyBlock,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        // The task row is locked first: declaring paths locks it too, and a post to the task's
        // thread takes it `FOR SHARE`, so neither can commit between the marks read here and
        // the transition.
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): a subtask's transition takes `TASK_LOCK`, and it
        // comes before any row lock, so take it before locking the row.
        if is_subtask(&mut tx, guard.task).await? {
            task_lock(&mut tx).await?;
        }
        let Some(task) = task_locked(&mut tx, guard.task).await? else {
            return Ok(None);
        };
        if task.status != crate::domain::TaskStatus::Claimed
            || task.owner_session_id != Some(guard.owner)
            || task.version != guard.version
        {
            return Ok(None);
        }
        // The owner must still be between turns: not busy, and not reserved for a wake that
        // is about to start one. `FOR SHARE` holds a turn report (an UPDATE of the row) until
        // this transaction ends, so it cannot slip in between this read and the transition.
        let free: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM sessions
              WHERE id = $1 AND turn_state <> 'busy'
                AND (wake_until IS NULL OR wake_until <= $2)
              FOR SHARE",
        )
        .bind(guard.owner.as_uuid())
        .bind(req.now)
        .fetch_optional(&mut *tx)
        .await?;
        if free.is_none() {
            return Ok(None);
        }
        let marks = marks_in(&mut tx, guard.task, guard.owner_agent).await?;
        if marks
            .progress_at
            .max(marks.rearm_at)
            .is_some_and(|at| at > guard.since)
        {
            return Ok(None);
        }
        let done = transition_in(&mut tx, req, None).await?;
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn autonomy_open_tasks(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
               WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)
                 AND NOT sanctioned
                 AND request_depth = 0
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= $2))
                 AND NOT EXISTS (SELECT 1 FROM tasks c
                                  WHERE c.parent_id = tasks.id
                                    AND c.status NOT IN ('done', 'cancelled'))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.wake_task_id = tasks.id AND s.wake_until > $2)
                 AND ",
            blockers_clear!(),
            "
               ORDER BY ",
            priority_rank!(),
            " DESC, created_at, id
               LIMIT $3"
        ))
        .bind(project.as_uuid())
        .bind(now)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }
}

/// The marks of `task` for its owner's agent `owner`, on `conn`.
async fn marks_in(
    conn: &mut sqlx::PgConnection,
    task: TaskId,
    owner: AgentId,
) -> StoreResult<AutonomyMarks> {
    let row = sqlx::query(
        "SELECT
               (SELECT MAX(e.created_at) FROM task_events e
                  LEFT JOIN agents ea ON ea.id = e.actor_agent_id
                 WHERE e.task_id = $1
                   AND ((COALESCE(ea.merged_into, e.actor_agent_id)
                           = COALESCE((SELECT merged_into FROM agents WHERE id = $2), $2)
                         AND e.kind NOT IN ('renewed', 'workspace'))
                        OR e.kind IN ('pr_linked', 'pr_relinked', 'pr_paths', 'stage_reached')))
                 AS progress_at,
               (SELECT MAX(at) FROM (
                  SELECT e.created_at AS at FROM task_events e
                   WHERE e.task_id = $1
                     AND e.kind IN ('claimed', 'lease_expired_takeover', 'unblocked',
                                    'reopened', 'plan_approved', 'plan_changes_requested')
                  UNION ALL
                  SELECT m.created_at FROM messages m
                   WHERE m.task_id = $1 AND m.from_agent_id IS NULL AND m.kind = 'message')
                  AS marks)
                 AS rearm_at",
    )
    .bind(task.as_uuid())
    .bind(owner.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    Ok(AutonomyMarks {
        progress_at: row.try_get("progress_at")?,
        rearm_at: row.try_get("rearm_at")?,
    })
}
