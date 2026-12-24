//! Autonomy's reads: progress and re-arm marks, and the open tasks it may route.

use sqlx::Row;
use time::OffsetDateTime;

use uuid::Uuid;

use crate::domain::{AgentId, ProjectId, Task, TaskId, WakeTrigger};
use crate::store::{
    AutonomyBlock, AutonomyMarks, StoreResult, TaskWakes, TransitionRequest, Transitioned,
};

use super::PostgresStore;
use super::common::{begin, is_subtask, task_from, task_lock, task_locked, transition_in};

/// How many tasks wait on `tasks` (unclosed tasks with a `blocked-by` link to it, plus an
/// unclosed parent), as `autonomy_unblocks` counts: the open-task reads order by it first,
/// so their limit keeps the pick order's unblockers (`service::autonomy::pick`).
macro_rules! waited_on {
    () => {
        "((SELECT COUNT(DISTINCT wl.task_id) FROM task_links wl JOIN tasks wt ON wt.id = wl.task_id WHERE wl.kind = 'blocked-by' AND wl.target_id = tasks.id AND wt.status NOT IN ('done', 'cancelled')) + CASE WHEN EXISTS (SELECT 1 FROM tasks wp WHERE wp.id = tasks.parent_id AND wp.status NOT IN ('done', 'cancelled')) THEN 1 ELSE 0 END)"
    };
}

impl PostgresStore {
    pub(super) async fn autonomy_unblocks(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, u32)>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = tasks.iter().map(|t| t.as_uuid()).collect();
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(
            "WITH waits(id, waiter) AS (
                    SELECT bl.target_id, bl.task_id FROM task_links bl
                      JOIN tasks w ON w.id = bl.task_id
                     WHERE bl.kind = 'blocked-by' AND bl.target_id = ANY($1)
                       AND w.status NOT IN ('done', 'cancelled')
                    UNION
                    SELECT c.id, c.parent_id FROM tasks c
                      JOIN tasks p ON p.id = c.parent_id
                     WHERE c.id = ANY($1) AND p.status NOT IN ('done', 'cancelled'))
             SELECT id, COUNT(DISTINCT waiter) FROM waits GROUP BY id",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(t, n)| (t.into(), u32::try_from(n).unwrap_or(u32::MAX)))
            .collect())
    }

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
        // A parent whose subtask was taken on after the pass read it progresses through it.
        // A subtask's claim or transition locks this row too, so it is seen or waits.
        let live_child: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM tasks
              WHERE parent_id = $1
                AND status IN ('planning', 'claimed', 'blocked', 'review', 'delivering')
              LIMIT 1",
        )
        .bind(guard.task.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        if live_child.is_some() {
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
        if let Some(done) = &done {
            super::tasks::enqueue_source_lifecycle_in(&mut tx, &done.task, req.now).await?;
        }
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
                 AND NOT EXISTS (SELECT 1 FROM fleet_runs fr
                                  WHERE fr.task_id = tasks.id
                                    AND fr.status IN ('queued', 'claimed', 'preparing', 'running'))
                 AND ",
            blockers_clear!(),
            "
               ORDER BY ",
            waited_on!(),
            " DESC, ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id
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

    pub(super) async fn autonomy_marks_many(
        &self,
        pairs: &[(TaskId, AgentId)],
    ) -> StoreResult<Vec<(TaskId, AutonomyMarks)>> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let tasks: Vec<Uuid> = pairs.iter().map(|(t, _)| t.as_uuid()).collect();
        let owners: Vec<Uuid> = pairs.iter().map(|(_, a)| a.as_uuid()).collect();
        // `marks_in`'s two marks for every pair at once (`GREATEST` skips a NULL).
        let rows = sqlx::query(
            "SELECT asked.task_id,
               (SELECT MAX(e.created_at) FROM task_events e
                  LEFT JOIN agents ea ON ea.id = e.actor_agent_id
                 WHERE e.task_id = asked.task_id
                   AND ((COALESCE(ea.merged_into, e.actor_agent_id)
                           = COALESCE((SELECT merged_into FROM agents WHERE id = asked.owner),
                                      asked.owner)
                         AND e.kind NOT IN ('renewed', 'workspace'))
                        OR e.kind IN ('pr_linked', 'pr_relinked', 'pr_paths', 'stage_reached')))
                 AS progress_at,
               GREATEST(
                 (SELECT MAX(e.created_at) FROM task_events e
                   WHERE e.task_id = asked.task_id
                     AND e.kind IN ('claimed', 'lease_expired_takeover', 'unblocked',
                                    'reopened', 'plan_approved', 'plan_changes_requested')),
                 (SELECT MAX(m.created_at) FROM messages m
                   WHERE m.task_id = asked.task_id AND m.from_agent_id IS NULL
                     AND m.kind = 'message'))
                 AS rearm_at
             FROM unnest($1::uuid[], $2::uuid[]) AS asked(task_id, owner)",
        )
        .bind(&tasks)
        .bind(&owners)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get::<Uuid, _>("task_id")?.into(),
                    AutonomyMarks {
                        progress_at: row.try_get("progress_at")?,
                        rearm_at: row.try_get("rearm_at")?,
                    },
                ))
            })
            .collect()
    }

    pub(super) async fn autonomy_wake_counts(
        &self,
        tasks: &[(TaskId, OffsetDateTime)],
        triggers: Option<&[WakeTrigger]>,
    ) -> StoreResult<Vec<TaskWakes>> {
        if tasks.is_empty() || triggers.is_some_and(<[WakeTrigger]>::is_empty) {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = tasks.iter().map(|(t, _)| t.as_uuid()).collect();
        let since: Vec<OffsetDateTime> = tasks.iter().map(|(_, s)| *s).collect();
        let triggers: Option<Vec<String>> =
            triggers.map(|t| t.iter().map(|t| t.as_str().to_string()).collect());
        let rows: Vec<(Uuid, i64, OffsetDateTime)> = sqlx::query_as(
            "SELECT asked.task_id, COUNT(*), MAX(w.created_at)
               FROM unnest($1::uuid[], $2::timestamptz[]) AS asked(task_id, since)
               JOIN wake_attempts w
                 ON w.task_id = asked.task_id AND w.kind = 'wake' AND w.outcome = 'sent'
                AND w.created_at >= asked.since
              WHERE $3::text[] IS NULL OR w.trigger = ANY($3)
              GROUP BY asked.task_id",
        )
        .bind(&ids)
        .bind(&since)
        .bind(&triggers)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(task, sent, last)| TaskWakes {
                task: task.into(),
                sent: u32::try_from(sent).unwrap_or(u32::MAX),
                last,
            })
            .collect())
    }

    pub(super) async fn autonomy_reopened_at(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, OffsetDateTime)>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = tasks.iter().map(|t| t.as_uuid()).collect();
        let rows: Vec<(Uuid, OffsetDateTime)> = sqlx::query_as(
            "SELECT task_id, MAX(created_at) FROM task_events
              WHERE task_id = ANY($1)
                AND kind IN ('released', 'force_released', 'request_approved', 'reopened')
              GROUP BY task_id",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows.into_iter().map(|(t, at)| (t.into(), at)).collect())
    }

    pub(super) async fn autonomy_open_tasks_many(
        &self,
        projects: &[ProjectId],
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Vec<(ProjectId, Task)>> {
        if projects.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = projects.iter().map(|p| p.as_uuid()).collect();
        // `autonomy_open_tasks`'s rows and order for each asked project, at most `limit` each.
        let rows = sqlx::query(concat!(
            "WITH asked AS (SELECT DISTINCT unnest($1::uuid[]) AS asked_id),
                  homes AS (SELECT asked_id, COALESCE((SELECT merged_into FROM projects
                              WHERE id = asked_id), asked_id) AS home_id FROM asked)
             SELECT * FROM (SELECT homes.asked_id, ",
            task_cols!(),
            ", ROW_NUMBER() OVER (PARTITION BY homes.asked_id ORDER BY ",
            waited_on!(),
            " DESC, ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id) AS pos
               FROM homes JOIN tasks ON tasks.project_id = homes.home_id
               WHERE NOT sanctioned
                 AND request_depth = 0
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= $2))
                 AND NOT EXISTS (SELECT 1 FROM tasks c
                                  WHERE c.parent_id = tasks.id
                                    AND c.status NOT IN ('done', 'cancelled'))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.wake_task_id = tasks.id AND s.wake_until > $2)
                 AND NOT EXISTS (SELECT 1 FROM fleet_runs fr
                                  WHERE fr.task_id = tasks.id
                                    AND fr.status IN ('queued', 'claimed', 'preparing', 'running'))
                 AND ",
            blockers_clear!(),
            ") ranked
             WHERE pos <= $3
             ORDER BY asked_id, pos"
        ))
        .bind(&ids)
        .bind(now)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| Ok((row.try_get::<Uuid, _>("asked_id")?.into(), task_from(row)?)))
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

impl PostgresStore {
    pub(super) async fn put_autonomy_snapshot(
        &self,
        row: &crate::store::AutonomySnapshotRow,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        // The guard is the rule: a snapshot computed earlier than the stored one never
        // replaces it.
        let stored = sqlx::query(
            "INSERT INTO autonomy_snapshots (computed_at, payload)
             VALUES ($1, $2)
             ON CONFLICT (scope_id) DO UPDATE SET
                 computed_at = excluded.computed_at, payload = excluded.payload
             WHERE excluded.computed_at >= autonomy_snapshots.computed_at",
        )
        .bind(row.computed_at)
        .bind(&row.payload)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(stored)
    }

    pub(super) async fn autonomy_snapshot(
        &self,
    ) -> StoreResult<Option<crate::store::AutonomySnapshotRow>> {
        let row = sqlx::query(
            "SELECT computed_at, payload FROM autonomy_snapshots
              WHERE scope_id = axl_current_scope()",
        )
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(crate::store::AutonomySnapshotRow {
                computed_at: r.try_get("computed_at")?,
                payload: r.try_get("payload")?,
            })
        })
        .transpose()
    }
}
