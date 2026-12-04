//! Related links between tasks.

use sqlx::Row;

use crate::domain::{TaskId, TaskLink, TaskStatus};
use crate::store::{RelateRequest, Related, StoreError, StoreResult, related_payload};

use super::SqliteStore;
use super::common::{insert_event, task_from, transition_in, ts, uuid_of};

impl SqliteStore {
    pub(super) async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related> {
        let in_scope = self.db.scope();
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.to_string()), Some(s.to_string())),
            None => (None, None),
        };
        let id = req.task.to_string();
        let mut tx = self.db.write().await?;
        // The guard, as a read under the write lock (a no-op change writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE scope_id = ?1 AND id = ?2
               AND (?3 IS NULL OR created_by_agent_id = ?3
                    OR (owner_session_id = ?4
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))"
        ))
        .bind(in_scope)
        .bind(&id)
        .bind(&agent)
        .bind(&session)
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
             WHERE scope_id = ?1
               AND ((task_id = ?2 AND target_id = ?3) OR (task_id = ?3 AND target_id = ?2))";
        let mut removed = Vec::new();
        for other in req.remove {
            let gone = sqlx::query(UNLINK)
                .bind(in_scope)
                .bind(&id)
                .bind(other.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if gone > 0 {
                removed.push(*other);
            }
        }
        let mut added = Vec::new();
        for (target, kind) in req.add {
            let target_s = target.to_string();
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM tasks WHERE scope_id = ?1 AND id = ?2")
                    .bind(in_scope)
                    .bind(&target_s)
                    .fetch_optional(&mut *tx)
                    .await?;
            if exists.is_none() {
                return Ok(Related::UnknownTarget(*target));
            }
            let same: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM task_links WHERE scope_id = ?1 AND task_id = ?2 AND target_id = ?3
                 AND kind = ?4",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(&target_s)
            .bind(kind.as_str())
            .fetch_optional(&mut *tx)
            .await?;
            if same.is_some() {
                continue;
            }
            sqlx::query(UNLINK)
                .bind(in_scope)
                .bind(&id)
                .bind(&target_s)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO task_links (scope_id, task_id, target_id, kind,
                                         created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(&target_s)
            .bind(kind.as_str())
            .bind(ts::enc(req.event.at))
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
                "SELECT COUNT(*) FROM task_links WHERE scope_id = ?1 AND (task_id = ?2
                 OR target_id = ?2)",
            )
            .bind(in_scope)
            .bind(t.to_string())
            .fetch_one(&mut *tx)
            .await?;
            if n > i64::from(req.max_links) {
                return Ok(Related::TooMany(t));
            }
        }
        // A re-added duplicate link changes no link, only the cancellation below.
        if !added.is_empty() || !removed.is_empty() {
            task = sqlx::query(concat!(
                "UPDATE tasks SET version = version + 1, updated_at = ?2 WHERE scope_id = ?1
                 AND id = ?3 RETURNING ",
                task_cols!()
            ))
            .bind(in_scope)
            .bind(ts::enc(req.event.at))
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(StoreError::from)
            .and_then(|row| task_from(&row))?;
            let mut event = req.event.clone();
            event.payload = Some(related_payload(&added, &removed));
            insert_event(&mut tx, in_scope, &event, req.token).await?;
        }
        let cancelled = match &req.cancel {
            Some(cancel) if task.status != TaskStatus::Cancelled => {
                let done = transition_in(&mut tx, in_scope, cancel, None)
                    .await?
                    .ok_or_else(|| {
                        StoreError::Corrupt(format!(
                            "task {} did not cancel under its lock",
                            req.task
                        ))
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
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT task_id, target_id, kind, created_at FROM task_links
             WHERE scope_id = ?1 AND (task_id = ?2 OR target_id = ?2) ORDER BY
               created_at, task_id, target_id",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(TaskLink {
                task_id: uuid_of(&row.try_get::<String, _>("task_id")?)?,
                target_id: uuid_of(&row.try_get::<String, _>("target_id")?)?,
                kind: row
                    .try_get::<String, _>("kind")?
                    .parse()
                    .map_err(StoreError::Corrupt)?,
                created_at: ts::dec(&row.try_get::<String, _>("created_at")?)?,
            })
        })
        .collect()
    }
}
