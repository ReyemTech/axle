//! Related links between tasks.

use sqlx::Row;
use uuid::Uuid;

use crate::domain::{TaskId, TaskLink, TaskStatus};
use crate::store::{RelateRequest, Related, StoreError, StoreResult, related_payload};

use super::PostgresStore;
use super::common::{begin, insert_event, parse_text, task_from, task_lock, transition_in};

impl PostgresStore {
    pub(super) async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related> {
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.as_uuid()), Some(s.as_uuid())),
            None => (None, None),
        };
        let id = req.task.as_uuid();
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): link writes count and lock other tasks' rows
        // (a duplicate's cancellation may lock its parent), so they take it first and run one
        // at a time.
        task_lock(&mut tx).await?;
        // The guard, as a locking read (a no-op change writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = $1
               AND ($2::uuid IS NULL OR created_by_agent_id = $2
                    OR (owner_session_id = $3::uuid
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))
             FOR UPDATE"
        ))
        .bind(id)
        .bind(agent)
        .bind(session)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        let Some(mut task) = guarded else {
            tx.commit().await?;
            return Ok(Related::Denied);
        };
        if req.cancel.is_some() && task.status == TaskStatus::Done {
            return Ok(Related::DuplicateOfDone);
        }
        const UNLINK: &str = "DELETE FROM task_links
             WHERE (task_id = $1 AND target_id = $2) OR (task_id = $2 AND target_id = $1)";
        let mut removed = Vec::new();
        for other in req.remove {
            let gone = sqlx::query(UNLINK)
                .bind(id)
                .bind(other.as_uuid())
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if gone > 0 {
                removed.push(*other);
            }
        }
        let mut added = Vec::new();
        for (target, kind) in req.add {
            let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM tasks WHERE id = $1")
                .bind(target.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
            if exists.is_none() {
                return Ok(Related::UnknownTarget(*target));
            }
            let same: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM task_links WHERE task_id = $1 AND target_id = $2 AND kind = $3",
            )
            .bind(id)
            .bind(target.as_uuid())
            .bind(kind.as_str())
            .fetch_optional(&mut *tx)
            .await?;
            if same.is_some() {
                continue;
            }
            sqlx::query(UNLINK)
                .bind(id)
                .bind(target.as_uuid())
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO task_links (task_id, target_id, kind, created_at)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind(target.as_uuid())
            .bind(kind.as_str())
            .bind(req.event.at)
            .execute(&mut *tx)
            .await?;
            added.push(TaskLink {
                task_id: req.task,
                target_id: *target,
                kind: *kind,
                created_at: req.event.at,
            });
        }
        if added.is_empty() && removed.is_empty() && req.cancel.is_none() {
            tx.commit().await?;
            return Ok(Related::Applied {
                task,
                added,
                removed,
                cancelled: None,
            });
        }
        let touched = std::iter::once(req.task).chain(added.iter().map(|l| l.target_id));
        for t in touched {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM task_links WHERE task_id = $1 OR target_id = $1",
            )
            .bind(t.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            if n > i64::from(req.max_links) {
                return Ok(Related::TooMany(t));
            }
        }
        // A re-added duplicate link changes no link, only the cancellation below.
        if !added.is_empty() || !removed.is_empty() {
            task = sqlx::query(concat!(
                "UPDATE tasks SET version = version + 1, updated_at = $1 WHERE id = $2 RETURNING ",
                task_cols!()
            ))
            .bind(req.event.at)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(StoreError::from)
            .and_then(|row| task_from(&row))?;
            let mut event = req.event.clone();
            event.payload = Some(related_payload(&added, &removed));
            insert_event(&mut tx, &event, req.token).await?;
        }
        let cancelled = match &req.cancel {
            Some(cancel) if task.status != TaskStatus::Cancelled => {
                let done = transition_in(&mut tx, cancel, None).await?.ok_or_else(|| {
                    StoreError::Corrupt(format!("task {} did not cancel under its lock", req.task))
                })?;
                task = done.task.clone();
                Some(done)
            }
            _ => None,
        };
        tx.commit().await?;
        Ok(Related::Applied {
            task,
            added,
            removed,
            cancelled,
        })
    }

    pub(super) async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        sqlx::query(
            "SELECT task_id, target_id, kind, created_at FROM task_links
             WHERE task_id = $1 OR target_id = $1 ORDER BY created_at, task_id, target_id",
        )
        .bind(task.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(TaskLink {
                task_id: row.try_get::<Uuid, _>("task_id")?.into(),
                target_id: row.try_get::<Uuid, _>("target_id")?.into(),
                kind: parse_text(row.try_get("kind")?)?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
    }
}
