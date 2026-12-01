//! Autonomy's reads: progress and re-arm marks, and the open tasks it may route.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{AgentId, ProjectId, Task, TaskId};
use crate::store::{AutonomyMarks, StoreResult};

use super::PostgresStore;
use super::common::task_from;

impl PostgresStore {
    pub(super) async fn autonomy_marks(
        &self,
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
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(AutonomyMarks {
            progress_at: row.try_get("progress_at")?,
            rearm_at: row.try_get("rearm_at")?,
        })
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
               ORDER BY created_at, id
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
