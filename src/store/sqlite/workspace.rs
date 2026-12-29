//! A task's workspace (branch, worktree, host) for resume.

use sqlx::{Row, SqliteConnection};

use crate::domain::{ProjectId, Task, TaskEvent, TaskEventKind, TaskId, Workspace};
use crate::store::{
    PushWrite, StoreResult, StoredWorkspace, TaskPush, WorkspaceWrite, workspace_change,
    workspace_payload,
};

use super::SqliteStore;
use super::common::{insert_event, live_agent, opt_uuid, task_from, ts, uuid_of};

/// The task's stored workspace, as `workspace_change` reads it.
async fn stored_workspace(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<Option<StoredWorkspace>> {
    let row = sqlx::query(
        "SELECT host, path, branch, explicit, pin_session FROM task_workspaces
         WHERE scope_id = ?1 AND task_id = ?2",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .fetch_optional(&mut *c)
    .await?;
    row.map(|r| {
        Ok(StoredWorkspace {
            host: r.try_get("host")?,
            path: r.try_get("path")?,
            branch: r.try_get("branch")?,
            explicit: r.try_get("explicit")?,
            pin_session: opt_uuid(&r, "pin_session")?,
        })
    })
    .transpose()
}

/// A task whose work moved (another path or branch) no longer has its recorded push hold
/// all of it: the push is marked unpushed (`handoff_ready` is false) until the next one,
/// and the move's time (server clock) is kept, so a late report observed before the move
/// cannot undo it.
async fn invalidate_push(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    stored: Option<&StoredWorkspace>,
    next: &StoredWorkspace,
    now: time::OffsetDateTime,
) -> StoreResult<()> {
    if stored.is_some_and(|s| s.path == next.path && s.branch == next.branch) {
        return Ok(());
    }
    sqlx::query(
        "UPDATE tasks SET pushed_unpushed = 1, pushed_moved_at = ?3
          WHERE scope_id = ?1 AND id = ?2 AND pushed_head IS NOT NULL",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(ts::enc(now))
    .execute(&mut *c)
    .await?;
    Ok(())
}

impl SqliteStore {
    pub(super) async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // The tasks the write may touch, read under the write lock: the one task an explicit
        // write names (when its creator or holder asks), else every task the session holds.
        let rows = match w.explicit {
            Some((task, agent)) => {
                let agent = live_agent(&mut tx, in_scope, agent).await?;
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE scope_id = ?1 AND id = ?2 AND status NOT IN ('done', 'cancelled')
                       AND (created_by_agent_id = ?3
                            OR (owner_session_id = ?4
                                AND status IN ('planning', 'claimed', 'blocked', 'review')))"
                ))
                .bind(in_scope)
                .bind(task.to_string())
                .bind(agent.to_string())
                .bind(w.session.to_string())
                .fetch_all(&mut *tx)
                .await?
            }
            None => {
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE scope_id = ?1 AND owner_session_id = ?2
                       AND status IN ('planning', 'claimed', 'blocked', 'review')
                     ORDER BY id"
                ))
                .bind(in_scope)
                .bind(w.session.to_string())
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let tasks: Vec<Task> = rows.iter().map(task_from).collect::<StoreResult<_>>()?;
        let mut changed = Vec::new();
        for task in tasks {
            let stored = stored_workspace(&mut tx, in_scope, task.id).await?;
            let Some(next) = workspace_change(stored.as_ref(), w, task.owner_session_id) else {
                continue;
            };
            sqlx::query(
                "INSERT INTO task_workspaces
                     (scope_id, task_id, host, path, branch, explicit, pin_session, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (task_id) DO UPDATE
                    SET host = excluded.host, path = excluded.path, branch = excluded.branch,
                        explicit = excluded.explicit, pin_session = excluded.pin_session,
                        updated_at = excluded.updated_at",
            )
            .bind(in_scope)
            .bind(task.id.to_string())
            .bind(&next.host)
            .bind(&next.path)
            .bind(&next.branch)
            .bind(next.explicit)
            .bind(next.pin_session.map(|s| s.to_string()))
            .bind(ts::enc(w.now))
            .execute(&mut *tx)
            .await?;
            invalidate_push(&mut tx, in_scope, task.id, stored.as_ref(), &next, w.now).await?;
            let event = TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task.id,
                at: w.now,
                actor: w.actor,
                kind: TaskEventKind::Workspace,
                note: None,
                payload: Some(workspace_payload(
                    &next,
                    stored.as_ref(),
                    w.explicit.is_some(),
                )),
            };
            insert_event(&mut tx, in_scope, &event, w.token).await?;
            changed.push(task);
        }
        tx.commit().await?;
        Ok(changed)
    }

    pub(super) async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        let in_scope = self.db.scope();
        let row = sqlx::query(
            "SELECT host, path, branch, explicit, updated_at FROM task_workspaces
              WHERE scope_id = ?1 AND task_id = ?2",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            let at: String = r.try_get("updated_at")?;
            Ok(Workspace {
                host: r.try_get("host")?,
                path: r.try_get("path")?,
                branch: r.try_get("branch")?,
                explicit: r.try_get("explicit")?,
                updated_at: ts::dec(&at)?,
            })
        })
        .transpose()
    }

    pub(super) async fn tasks_at_workspace(
        &self,
        project: ProjectId,
        host: &str,
        path: Option<&str>,
        branch: Option<&str>,
    ) -> StoreResult<Vec<TaskId>> {
        let in_scope = self.db.scope();
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT w.task_id FROM task_workspaces w
               JOIN tasks t ON t.scope_id = ?1 AND t.id = w.task_id
              WHERE w.scope_id = ?1 AND t.project_id = ?2 AND w.host = ?3
                AND (w.path = ?4 OR w.branch = ?5)
              ORDER BY w.task_id",
        )
        .bind(in_scope)
        .bind(project.to_string())
        .bind(host)
        .bind(path)
        .bind(branch)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(|id| uuid_of(id)).collect()
    }

    pub(super) async fn record_push(&self, w: &PushWrite<'_>) -> StoreResult<Vec<TaskId>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let rows: Vec<String> = sqlx::query_scalar(
            "UPDATE tasks
                SET pushed_branch = ?3, pushed_head = ?4, pushed_unpushed = ?5, pushed_at = ?6,
                    pushed_session = ?2,
                    build_push_observed_at = CASE WHEN ?8 THEN build_push_observed_at
                                                  ELSE ?9 END
              WHERE scope_id = ?1 AND owner_session_id = ?2
                AND status IN ('planning', 'claimed', 'blocked', 'review', 'delivering')
                AND (NOT ?8 OR pushed_branch IS NULL OR pushed_branch = ?3)
                AND (pushed_at IS NULL OR pushed_session IS NOT ?2 OR pushed_at <= ?6)
                AND (pushed_moved_at IS NULL OR pushed_moved_at <= ?9)
                AND (EXISTS (SELECT 1 FROM task_workspaces w
                              WHERE w.scope_id = ?1 AND w.task_id = tasks.id
                                AND w.branch = ?3 AND w.path = ?7)
                     OR (EXISTS (SELECT 1 FROM task_prs p
                                  WHERE p.scope_id = ?1 AND p.task_id = tasks.id
                                    AND p.head_ref = ?3)
                         AND NOT EXISTS (SELECT 1 FROM task_workspaces w
                                          WHERE w.scope_id = ?1 AND w.task_id = tasks.id
                                            AND w.branch = ?3 AND w.path <> ?7)))
              RETURNING id",
        )
        .bind(in_scope)
        .bind(w.session.to_string())
        .bind(w.branch)
        .bind(w.head)
        .bind(w.unpushed)
        .bind(ts::enc(w.observed))
        .bind(w.path)
        .bind(w.watched)
        .bind(ts::enc(w.observed_server))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut ids: Vec<TaskId> = rows
            .iter()
            .map(|id| uuid_of(id))
            .collect::<StoreResult<_>>()?;
        ids.sort();
        Ok(ids)
    }

    pub(super) async fn task_push(&self, task: TaskId) -> StoreResult<Option<TaskPush>> {
        let in_scope = self.db.scope();
        let row = sqlx::query(
            "SELECT pushed_session, pushed_branch, pushed_head, pushed_unpushed, pushed_at FROM tasks
              WHERE scope_id = ?1 AND id = ?2 AND pushed_head IS NOT NULL",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            let at: String = r.try_get("pushed_at")?;
            let session: String = r.try_get("pushed_session")?;
            Ok(TaskPush {
                session: uuid_of(&session)?,
                branch: r.try_get("pushed_branch")?,
                head: r.try_get("pushed_head")?,
                unpushed: r.try_get("pushed_unpushed")?,
                at: ts::dec(&at)?,
            })
        })
        .transpose()
    }
}
