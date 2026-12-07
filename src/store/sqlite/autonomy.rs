//! Autonomy's reads: progress and re-arm marks, and the open tasks it may route.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{AgentId, ProjectId, Task, TaskId};
use crate::store::{AutonomyBlock, AutonomyMarks, StoreResult, TransitionRequest, Transitioned};

use super::SqliteStore;
use super::common::{task_from, transition_in, ts};

impl SqliteStore {
    pub(super) async fn autonomy_marks(
        &self,
        task: TaskId,
        owner: AgentId,
    ) -> StoreResult<AutonomyMarks> {
        marks_in(&mut *self.db.read().await?, self.db.scope(), task, owner).await
    }

    pub(super) async fn block_for_autonomy(
        &self,
        guard: &AutonomyBlock,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        let in_scope = self.db.scope();
        // One write transaction: SQLite runs no other write until it ends, so the marks read
        // here are the ones the transition commits over.
        let mut tx = self.db.write().await?;
        let held: Option<i64> = sqlx::query_scalar(
            "SELECT version FROM tasks
              WHERE scope_id = ?1 AND id = ?2 AND status = 'claimed' AND owner_session_id = ?3",
        )
        .bind(in_scope)
        .bind(guard.task.to_string())
        .bind(guard.owner.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if held != Some(guard.version) {
            return Ok(None);
        }
        // The owner must still be between turns: not busy, and not reserved for a wake that
        // is about to start one (a turn begun after the pass read the session).
        let free: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM sessions
              WHERE scope_id = ?1 AND id = ?2 AND turn_state <> 'busy'
                AND (wake_until IS NULL OR wake_until <= ?3)",
        )
        .bind(in_scope)
        .bind(guard.owner.to_string())
        .bind(ts::enc(req.now))
        .fetch_optional(&mut *tx)
        .await?;
        if free.is_none() {
            return Ok(None);
        }
        let marks = marks_in(&mut tx, in_scope, guard.task, guard.owner_agent).await?;
        if marks
            .progress_at
            .max(marks.rearm_at)
            .is_some_and(|at| at > guard.since)
        {
            return Ok(None);
        }
        let done = transition_in(&mut tx, in_scope, req, None).await?;
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn autonomy_open_tasks(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<Task>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
               WHERE scope_id = ?1 AND project_id = COALESCE((SELECT merged_into FROM projects
                 WHERE scope_id = ?1 AND id = ?2), ?2)
                 AND sanctioned = 0
                 AND request_depth = 0
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= ?3))
                 AND NOT EXISTS (SELECT 1 FROM tasks c
                                  WHERE c.scope_id = ?1 AND c.parent_id = tasks.id
                                    AND c.status NOT IN ('done', 'cancelled'))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.scope_id = ?1 AND s.wake_task_id = tasks.id
                                    AND s.wake_until > ?3)
                 AND ",
            blockers_clear!(),
            "
               ORDER BY ",
            priority_rank!(),
            " DESC, created_at, id
               LIMIT ?4"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .bind(ts::enc(now))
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
    conn: &mut sqlx::SqliteConnection,
    in_scope: &str,
    task: TaskId,
    owner: AgentId,
) -> StoreResult<AutonomyMarks> {
    let row = sqlx::query(
        "SELECT
               (SELECT MAX(e.created_at) FROM task_events e
                  LEFT JOIN agents ea ON ea.scope_id = ?1 AND ea.id = e.actor_agent_id
                 WHERE e.scope_id = ?1 AND e.task_id = ?2
                   AND ((COALESCE(ea.merged_into, e.actor_agent_id)
                           = COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1
                             AND id = ?3), ?3)
                         AND e.kind NOT IN ('renewed', 'workspace'))
                        OR e.kind IN ('pr_linked', 'pr_relinked', 'pr_paths', 'stage_reached')))
                 AS progress_at,
               (SELECT MAX(at) FROM (
                  SELECT e.created_at AS at FROM task_events e
                   WHERE e.scope_id = ?1 AND e.task_id = ?2
                     AND e.kind IN ('claimed', 'lease_expired_takeover', 'unblocked',
                                    'reopened', 'plan_approved', 'plan_changes_requested')
                  UNION ALL
                  SELECT m.created_at FROM messages m
                   WHERE m.scope_id = ?1 AND m.task_id = ?2 AND m.from_agent_id IS NULL
                     AND m.kind = 'message'))
                 AS rearm_at",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(owner.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let at = |name: &str| -> StoreResult<Option<OffsetDateTime>> {
        row.try_get::<Option<String>, _>(name)?
            .map(|s| ts::dec(&s))
            .transpose()
    };
    Ok(AutonomyMarks {
        progress_at: at("progress_at")?,
        rearm_at: at("rearm_at")?,
    })
}
