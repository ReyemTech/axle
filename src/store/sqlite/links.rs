//! Related links between tasks.

use sqlx::{Row, SqliteConnection};

use crate::domain::{DependUntil, LinkKind, TaskId, TaskLink, TaskStatus};
use crate::store::{
    BLOCKER_DEPTH, RelateRequest, Related, StoreError, StoreResult, related_payload, until_for,
};

use super::SqliteStore;
use super::common::{insert_event, parse_text, task_from, transition_in, ts, until_of, uuid_of};

/// Whether `blocker` depends on `task`, directly or through other tasks, at most
/// `BLOCKER_DEPTH` deep: following `blocked-by` links and the `waiting_on` task of blocked
/// tasks. Then a link `task blocked-by blocker` would close a
/// cycle that nothing could break.
/// The pair's own link `blocker blocked-by task` is not followed: the new link replaces it.
async fn blocks_through(
    conn: &mut SqliteConnection,
    in_scope: &str,
    blocker: TaskId,
    task: TaskId,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE edges(src, dst) AS (
             SELECT task_id, target_id FROM task_links
              WHERE scope_id = ?1 AND kind = 'blocked-by'
                AND NOT (task_id = ?2 AND target_id = ?3)
             UNION ALL
             SELECT id, waiting_task_id FROM tasks
              WHERE scope_id = ?1 AND status = 'blocked' AND waiting_kind = 'task'
                AND waiting_task_id IS NOT NULL),
         chain(id, depth) AS (
             SELECT ?2, 0
             UNION
             SELECT edges.dst, chain.depth + 1 FROM chain
               JOIN edges ON edges.src = chain.id
              WHERE chain.depth < ?4)
         SELECT EXISTS (SELECT 1 FROM chain WHERE id = ?3)",
    )
    .bind(in_scope)
    .bind(blocker.to_string())
    .bind(task.to_string())
    .bind(i64::from(BLOCKER_DEPTH))
    .fetch_one(&mut *conn)
    .await?)
}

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
        let mut previous_until = Vec::new();
        let mut until_held = Vec::new();
        for (target, asked) in req.add {
            let target_s = target.to_string();
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM tasks WHERE scope_id = ?1 AND id = ?2")
                    .bind(in_scope)
                    .bind(&target_s)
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
                "SELECT until_stage FROM task_links WHERE scope_id = ?1 AND task_id = ?2
                 AND target_id = ?3 AND kind = ?4",
            )
            .bind(in_scope)
            .bind(from.to_string())
            .bind(to.to_string())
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
            // Refused before the pair's old link is touched: a refusal writes nothing.
            if kind == LinkKind::BlockedBy && blocks_through(&mut tx, in_scope, to, from).await? {
                tx.rollback().await?;
                return Ok(Related::Cycle(to));
            }
            sqlx::query(UNLINK)
                .bind(in_scope)
                .bind(&id)
                .bind(&target_s)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO task_links (scope_id, task_id, target_id, kind,
                                         created_at, until_stage) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(in_scope)
            .bind(from.to_string())
            .bind(to.to_string())
            .bind(kind.as_str())
            .bind(ts::enc(req.event.at))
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
                "SELECT COUNT(*) FROM task_links WHERE scope_id = ?1 AND (task_id = ?2
                 OR target_id = ?2)",
            )
            .bind(in_scope)
            .bind(t.to_string())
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
            event.payload = Some(related_payload(req.task, &added, &removed, &previous_until));
            insert_event(&mut tx, in_scope, &event, req.token).await?;
            // A changed `follow-up` link moves the fix-forwards these tasks' merges link.
            let tasks: Vec<TaskId> = std::iter::once(req.task)
                .chain(added.iter().map(|l| l.other(req.task)))
                .chain(removed.iter().copied())
                .collect();
            super::delivery_merges::relink_tasks(&mut tx, in_scope, &tasks).await?;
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
                super::tasks::enqueue_source_lifecycle_in(
                    &mut tx, in_scope, &done.task, cancel.now,
                )
                .await?;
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
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT task_id, target_id, kind, created_at, until_stage FROM task_links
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
                until: until_of(row, "kind", "until_stage")?,
            })
        })
        .collect()
    }
}
