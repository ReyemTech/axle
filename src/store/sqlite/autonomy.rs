//! Autonomy's reads: progress and re-arm marks, and the open tasks it may route.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{AgentId, ProjectId, Task, TaskId, WakeTrigger};
use crate::store::{
    AutonomyBlock, AutonomyMarks, StoreResult, TaskWakes, TransitionRequest, Transitioned,
};

use super::SqliteStore;
use super::common::{task_from, transition_in, ts, uuid_of};

/// A JSON array of `items`' text, for `json_each`.
fn json_list<T: ToString>(items: impl Iterator<Item = T>) -> String {
    serde_json::Value::from(items.map(|i| i.to_string()).collect::<Vec<_>>()).to_string()
}

/// How many tasks wait on `tasks` (unclosed tasks with a `blocked-by` link to it, plus an
/// unclosed parent), as `autonomy_unblocks` counts: the open-task reads order by it first,
/// so their limit keeps the pick order's unblockers (`service::autonomy::pick`).
macro_rules! waited_on {
    () => {
        "((SELECT COUNT(DISTINCT wl.task_id) FROM task_links wl JOIN tasks wt ON wt.scope_id = ?1 AND wt.id = wl.task_id WHERE wl.scope_id = ?1 AND wl.kind = 'blocked-by' AND wl.target_id = tasks.id AND wt.status NOT IN ('done', 'cancelled')) + CASE WHEN EXISTS (SELECT 1 FROM tasks wp WHERE wp.scope_id = ?1 AND wp.id = tasks.parent_id AND wp.status NOT IN ('done', 'cancelled')) THEN 1 ELSE 0 END)"
    };
}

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
        // A parent whose subtask was taken on after the pass read it progresses through it.
        let live_child: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM tasks
              WHERE scope_id = ?1 AND parent_id = ?2
                AND status IN ('planning', 'claimed', 'blocked', 'review', 'delivering')
              LIMIT 1",
        )
        .bind(in_scope)
        .bind(guard.task.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if live_child.is_some() {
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
        if let Some(done) = &done {
            super::tasks::enqueue_source_lifecycle_in(&mut tx, in_scope, &done.task, req.now)
                .await?;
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
                 AND NOT EXISTS (SELECT 1 FROM fleet_runs fr
                                  WHERE fr.scope_id = ?1 AND fr.task_id = tasks.id
                                    AND fr.status IN ('queued', 'claimed', 'preparing', 'running'))
                 AND ",
            blockers_clear!(),
            "
               ORDER BY ",
            waited_on!(),
            " DESC, ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id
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

    pub(super) async fn autonomy_marks_many(
        &self,
        pairs: &[(TaskId, AgentId)],
    ) -> StoreResult<Vec<(TaskId, AutonomyMarks)>> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let list = serde_json::Value::from(
            pairs
                .iter()
                .map(|(t, a)| serde_json::json!([t.to_string(), a.to_string()]))
                .collect::<Vec<_>>(),
        )
        .to_string();
        // `marks_in`'s two marks for every pair at once; the re-arm mark is the newer of its
        // event and its human post (SQLite's two-argument MAX is NULL when either is).
        let rows = sqlx::query(
            "WITH asked(task_id, owner) AS (
                 SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                   FROM json_each(?2)),
             marks AS (SELECT asked.task_id,
               (SELECT MAX(e.created_at) FROM task_events e
                  LEFT JOIN agents ea ON ea.scope_id = ?1 AND ea.id = e.actor_agent_id
                 WHERE e.scope_id = ?1 AND e.task_id = asked.task_id
                   AND ((COALESCE(ea.merged_into, e.actor_agent_id)
                           = COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1
                             AND id = asked.owner), asked.owner)
                         AND e.kind NOT IN ('renewed', 'workspace'))
                        OR e.kind IN ('pr_linked', 'pr_relinked', 'pr_paths', 'stage_reached')))
                 AS progress_at,
               (SELECT MAX(e.created_at) FROM task_events e
                 WHERE e.scope_id = ?1 AND e.task_id = asked.task_id
                   AND e.kind IN ('claimed', 'lease_expired_takeover', 'unblocked',
                                  'reopened', 'plan_approved', 'plan_changes_requested'))
                 AS event_at,
               (SELECT MAX(m.created_at) FROM messages m
                 WHERE m.scope_id = ?1 AND m.task_id = asked.task_id
                   AND m.from_agent_id IS NULL AND m.kind = 'message')
                 AS post_at
               FROM asked)
             SELECT task_id, progress_at,
                    CASE WHEN event_at IS NULL THEN post_at
                         WHEN post_at IS NULL OR event_at >= post_at THEN event_at
                         ELSE post_at END AS rearm_at
               FROM marks",
        )
        .bind(self.db.scope())
        .bind(list)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                let at = |name: &str| -> StoreResult<Option<OffsetDateTime>> {
                    row.try_get::<Option<String>, _>(name)?
                        .map(|s| ts::dec(&s))
                        .transpose()
                };
                Ok((
                    uuid_of(row.try_get("task_id")?)?,
                    AutonomyMarks {
                        progress_at: at("progress_at")?,
                        rearm_at: at("rearm_at")?,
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
        let list = serde_json::Value::from(
            tasks
                .iter()
                .map(|(t, since)| serde_json::json!([t.to_string(), ts::enc(*since)]))
                .collect::<Vec<_>>(),
        )
        .to_string();
        let rows: Vec<(String, i64, String)> = sqlx::query_as(
            "WITH asked(task_id, since) AS (
                 SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
                   FROM json_each(?2))
             SELECT asked.task_id, COUNT(*), MAX(w.created_at)
               FROM asked JOIN wake_attempts w
                 ON w.scope_id = ?1 AND w.task_id = asked.task_id
                AND w.kind = 'wake' AND w.outcome = 'sent' AND w.created_at >= asked.since
              WHERE ?3 IS NULL OR w.trigger IN (SELECT value FROM json_each(?3))
              GROUP BY asked.task_id",
        )
        .bind(self.db.scope())
        .bind(list)
        .bind(triggers.map(|t| json_list(t.iter().map(|t| t.as_str()))))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|(task, sent, last)| {
                Ok(TaskWakes {
                    task: uuid_of(task)?,
                    sent: u32::try_from(*sent).unwrap_or(u32::MAX),
                    last: ts::dec(last)?,
                })
            })
            .collect()
    }

    pub(super) async fn autonomy_reopened_at(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, OffsetDateTime)>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT task_id, MAX(created_at) FROM task_events
              WHERE scope_id = ?1 AND task_id IN (SELECT value FROM json_each(?2))
                AND kind IN ('released', 'force_released', 'request_approved', 'reopened')
              GROUP BY task_id",
        )
        .bind(self.db.scope())
        .bind(json_list(tasks.iter()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|(t, at)| Ok((uuid_of(t)?, ts::dec(at)?)))
            .collect()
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
        // `autonomy_open_tasks`'s rows and order for each asked project, at most `limit` each.
        let rows = sqlx::query(concat!(
            "WITH asked(asked_id) AS (SELECT DISTINCT value FROM json_each(?2)),
                  homes(asked_id, home_id) AS (
                    SELECT asked_id, COALESCE((SELECT merged_into FROM projects
                      WHERE scope_id = ?1 AND id = asked_id), asked_id) FROM asked)
             SELECT * FROM (SELECT homes.asked_id, ",
            task_cols!(),
            ", ROW_NUMBER() OVER (PARTITION BY homes.asked_id ORDER BY ",
            waited_on!(),
            " DESC, ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id) AS pos
               FROM homes JOIN tasks ON tasks.scope_id = ?1 AND tasks.project_id = homes.home_id
               WHERE sanctioned = 0
                 AND request_depth = 0
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= ?3))
                 AND NOT EXISTS (SELECT 1 FROM tasks c
                                  WHERE c.scope_id = ?1 AND c.parent_id = tasks.id
                                    AND c.status NOT IN ('done', 'cancelled'))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.scope_id = ?1 AND s.wake_task_id = tasks.id
                                    AND s.wake_until > ?3)
                 AND NOT EXISTS (SELECT 1 FROM fleet_runs fr
                                  WHERE fr.scope_id = ?1 AND fr.task_id = tasks.id
                                    AND fr.status IN ('queued', 'claimed', 'preparing', 'running'))
                 AND ",
            blockers_clear!(),
            ")
             WHERE pos <= ?4
             ORDER BY asked_id, pos"
        ))
        .bind(self.db.scope())
        .bind(json_list(projects.iter()))
        .bind(ts::enc(now))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| Ok((uuid_of(row.try_get("asked_id")?)?, task_from(row)?)))
            .collect()
    }
}

impl SqliteStore {
    pub(super) async fn autonomy_unblocks(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, u32)>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "WITH asked(id) AS (SELECT DISTINCT value FROM json_each(?2)),
                  waits(id, waiter) AS (
                    SELECT bl.target_id, bl.task_id FROM task_links bl
                      JOIN tasks w ON w.scope_id = ?1 AND w.id = bl.task_id
                     WHERE bl.scope_id = ?1 AND bl.kind = 'blocked-by'
                       AND bl.target_id IN (SELECT id FROM asked)
                       AND w.status NOT IN ('done', 'cancelled')
                    UNION
                    SELECT c.id, c.parent_id FROM tasks c
                      JOIN tasks p ON p.scope_id = ?1 AND p.id = c.parent_id
                     WHERE c.scope_id = ?1 AND c.id IN (SELECT id FROM asked)
                       AND p.status NOT IN ('done', 'cancelled'))
             SELECT id, COUNT(DISTINCT waiter) FROM waits GROUP BY id",
        )
        .bind(self.db.scope())
        .bind(json_list(tasks.iter()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.into_iter()
            .map(|(t, n)| Ok((uuid_of(&t)?, u32::try_from(n).unwrap_or(u32::MAX))))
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

impl SqliteStore {
    pub(super) async fn put_autonomy_snapshot(
        &self,
        row: &crate::store::AutonomySnapshotRow,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // The guard is the rule: a snapshot computed earlier than the stored one never
        // replaces it. Fixed-width UTC text compares in time order.
        let stored = sqlx::query(
            "INSERT INTO autonomy_snapshots (scope_id, computed_at, payload)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (scope_id) DO UPDATE SET
                 computed_at = excluded.computed_at, payload = excluded.payload
             WHERE excluded.computed_at >= autonomy_snapshots.computed_at",
        )
        .bind(in_scope)
        .bind(ts::enc(row.computed_at))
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
        let row =
            sqlx::query("SELECT computed_at, payload FROM autonomy_snapshots WHERE scope_id = ?1")
                .bind(self.db.scope())
                .fetch_optional(&mut *self.db.read().await?)
                .await?;
        row.map(|r| {
            Ok(crate::store::AutonomySnapshotRow {
                computed_at: ts::dec(r.try_get("computed_at")?)?,
                payload: r.try_get("payload")?,
            })
        })
        .transpose()
    }
}
