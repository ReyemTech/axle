//! Related links between tasks.

use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::domain::{DependUntil, LinkKind, TaskId, TaskLink, TaskStatus};
use crate::store::{
    BLOCKER_DEPTH, RelateRequest, Related, StoreError, StoreResult, related_payload, until_for,
};

use super::PostgresStore;
use super::common::{
    begin, insert_event, parse_text, task_from, task_lock, transition_in, until_of,
};

/// Whether `blocker` depends on `task`, directly or through other tasks, at most
/// `BLOCKER_DEPTH` deep: following `blocked-by` links and the `waiting_on` task of blocked
/// tasks. Then a link `task blocked-by blocker` would close a cycle that nothing could break.
/// The pair's own link `blocker blocked-by task` is not followed: the new link replaces it.
/// Under `TASK_LOCK`, so it sees every committed link and none is being written.
async fn blocks_through(
    conn: &mut PgConnection,
    blocker: TaskId,
    task: TaskId,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE edges(src, dst) AS (
             SELECT task_id, target_id FROM task_links
              WHERE kind = 'blocked-by' AND NOT (task_id = $1 AND target_id = $2)
             UNION ALL
             SELECT id, waiting_task_id FROM tasks
              WHERE status = 'blocked' AND waiting_kind = 'task'
                AND waiting_task_id IS NOT NULL),
         chain(id, depth) AS (
             SELECT $1::uuid, 0
             UNION
             SELECT edges.dst, chain.depth + 1 FROM chain
               JOIN edges ON edges.src = chain.id
              WHERE chain.depth < $3)
         SELECT EXISTS (SELECT 1 FROM chain WHERE id = $2)",
    )
    .bind(blocker.as_uuid())
    .bind(task.as_uuid())
    .bind(i32::try_from(BLOCKER_DEPTH).unwrap_or(i32::MAX))
    .fetch_one(&mut *conn)
    .await?)
}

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
        let mut previous_until = Vec::new();
        let mut until_held = Vec::new();
        for (target, asked) in req.add {
            let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM tasks WHERE id = $1")
                .bind(target.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
            if exists.is_none() {
                // Earlier additions and removals may have written: undo them.
                tx.rollback().await?;
                return Ok(Related::UnknownTarget(*target));
            }
            // `blocks` is stored as the target's `blocked-by` link.
            let (kind, reversed) = asked.stored();
            let (from, to) = if reversed {
                (*target, req.task)
            } else {
                (req.task, *target)
            };
            let blocked_by = kind == LinkKind::BlockedBy;
            // The caller's explicit `until`; `None` keeps an existing link's.
            let explicit = if blocked_by {
                until_for(req.until, *target)
            } else {
                None
            };
            // The pair's link of this kind and direction, and its `until` (`NULL`: merged).
            let same: Option<Option<String>> = sqlx::query_scalar(
                "SELECT until_stage FROM task_links WHERE task_id = $1 AND target_id = $2
                 AND kind = $3",
            )
            .bind(from.as_uuid())
            .bind(to.as_uuid())
            .bind(kind.as_str())
            .fetch_optional(&mut *tx)
            .await?;
            let replaced = match same {
                Some(stored) => {
                    let stored = stored
                        .as_deref()
                        .map(parse_text::<DependUntil>)
                        .transpose()?
                        .unwrap_or(DependUntil::Merged);
                    match explicit {
                        Some(u) if u != stored => Some(stored),
                        _ => {
                            if blocked_by {
                                until_held.push((*target, stored));
                            }
                            continue;
                        }
                    }
                }
                None => None,
            };
            // Written: the explicit `until`, else (a new link) the caller's default.
            let until = blocked_by.then(|| {
                explicit
                    .or_else(|| until_for(req.default_until, *target))
                    .unwrap_or(DependUntil::Merged)
            });
            if reversed {
                // The blocked task's row, so a claim of it in flight either commits first or
                // sees this link (its guard reads it after taking the same row lock). Under
                // `TASK_LOCK`, taken before the first row lock.
                sqlx::query("SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE")
                    .bind(from.as_uuid())
                    .execute(&mut *tx)
                    .await?;
            }
            // Refused before the pair's old link is touched: a refusal writes nothing.
            if kind == LinkKind::BlockedBy && blocks_through(&mut tx, to, from).await? {
                tx.rollback().await?;
                return Ok(Related::Cycle(to));
            }
            sqlx::query(UNLINK)
                .bind(id)
                .bind(target.as_uuid())
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO task_links (task_id, target_id, kind, created_at, until_stage)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(from.as_uuid())
            .bind(to.as_uuid())
            .bind(kind.as_str())
            .bind(req.event.at)
            .bind(until.map(|u| u.as_str()))
            .execute(&mut *tx)
            .await?;
            if let Some(p) = replaced {
                previous_until.push((*target, p));
            }
            if let Some(u) = until {
                until_held.push((*target, u));
            }
            added.push(TaskLink {
                task_id: from,
                target_id: to,
                kind,
                created_at: req.event.at,
                until,
            });
        }
        if added.is_empty() && removed.is_empty() && req.cancel.is_none() {
            tx.commit().await?;
            return Ok(Related::Applied {
                task,
                added,
                previous_until,
                removed,
                until: until_held,
                cancelled: None,
            });
        }
        let touched = std::iter::once(req.task).chain(added.iter().map(|l| l.other(req.task)));
        for t in touched {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM task_links WHERE task_id = $1 OR target_id = $1",
            )
            .bind(t.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            if n > i64::from(req.max_links) {
                tx.rollback().await?;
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
            event.payload = Some(related_payload(req.task, &added, &removed, &previous_until));
            insert_event(&mut tx, &event, req.token).await?;
            // A changed `follow-up` link moves the fix-forwards these tasks' merges link.
            let tasks: Vec<TaskId> = std::iter::once(req.task)
                .chain(added.iter().map(|l| l.other(req.task)))
                .chain(removed.iter().copied())
                .collect();
            super::delivery_merges::relink_tasks(&mut tx, &tasks).await?;
        }
        let cancelled = match &req.cancel {
            Some(cancel) if task.status != TaskStatus::Cancelled => {
                let done = transition_in(&mut tx, cancel, None).await?.ok_or_else(|| {
                    StoreError::Corrupt(format!("task {} did not cancel under its lock", req.task))
                })?;
                super::tasks::enqueue_source_lifecycle_in(&mut tx, &done.task, cancel.now).await?;
                task = done.task.clone();
                Some(done)
            }
            _ => None,
        };
        tx.commit().await?;
        Ok(Related::Applied {
            task,
            added,
            previous_until,
            removed,
            until: until_held,
            cancelled,
        })
    }

    pub(super) async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        sqlx::query(
            "SELECT task_id, target_id, kind, created_at, until_stage FROM task_links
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
                until: until_of(row, "kind", "until_stage")?,
            })
        })
        .collect()
    }
}
