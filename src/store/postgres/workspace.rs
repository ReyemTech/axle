//! A task's workspace (branch, worktree, host) for resume.

use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::domain::{ProjectId, Task, TaskEvent, TaskEventKind, TaskId, Workspace};
use crate::store::{
    PushWrite, StoreResult, StoredWorkspace, TaskPush, WorkspaceWrite, workspace_change,
    workspace_payload,
};

use super::PostgresStore;
use super::common::{begin, insert_event, live_agent, live_task, task_from, task_lock};

/// The task's stored workspace, as `workspace_change` reads it (row-locked: the caller holds
/// the task row, so this waits on no other task write).
async fn stored_workspace(
    c: &mut PgConnection,
    task: TaskId,
) -> StoreResult<Option<StoredWorkspace>> {
    let row = sqlx::query(
        "SELECT host, path, branch, explicit, pin_session FROM task_workspaces
          WHERE task_id = $1 FOR UPDATE",
    )
    .bind(task.as_uuid())
    .fetch_optional(&mut *c)
    .await?;
    row.map(|r| {
        Ok(StoredWorkspace {
            host: r.try_get("host")?,
            path: r.try_get("path")?,
            branch: r.try_get("branch")?,
            explicit: r.try_get("explicit")?,
            pin_session: r.try_get::<Option<Uuid>, _>("pin_session")?.map(Into::into),
        })
    })
    .transpose()
}

/// A task whose work moved (another path or branch) no longer has its recorded push hold
/// all of it: the push is marked unpushed (`handoff_ready` is false) until the next one,
/// and the move's time (server clock) is kept, so a late report observed before the move
/// cannot undo it.
async fn invalidate_push(
    c: &mut PgConnection,
    task: TaskId,
    stored: Option<&StoredWorkspace>,
    next: &StoredWorkspace,
    now: time::OffsetDateTime,
) -> StoreResult<()> {
    if stored.is_some_and(|s| s.path == next.path && s.branch == next.branch) {
        return Ok(());
    }
    sqlx::query(
        "UPDATE tasks SET pushed_unpushed = true, pushed_moved_at = $2
          WHERE id = $1 AND pushed_head IS NOT NULL",
    )
    .bind(task.as_uuid())
    .bind(now)
    .execute(&mut *c)
    .await?;
    Ok(())
}

impl PostgresStore {
    pub(super) async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        // MERGE_LOCK shared first (`begin`), so a merge cannot fold the caller's agent between
        // its resolution here and the commit.
        let mut tx = begin(&self.db).await?;
        let rows = match w.explicit {
            // One task row: no `TASK_LOCK` needed.
            Some((task, agent)) => {
                let agent = live_agent(&mut tx, agent).await?;
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE id = $1 AND status NOT IN ('done', 'cancelled')
                       AND (created_by_agent_id = $2
                            OR (owner_session_id = $3
                                AND status IN ('planning', 'claimed', 'blocked', 'review')))
                     FOR UPDATE"
                ))
                .bind(task.as_uuid())
                .bind(agent.as_uuid())
                .bind(w.session.as_uuid())
                .fetch_all(&mut *tx)
                .await?
            }
            // Every task the session holds: several rows, so `TASK_LOCK` before any row lock.
            None => {
                task_lock(&mut tx).await?;
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE owner_session_id = $1
                       AND status IN ('planning', 'claimed', 'blocked', 'review')
                     ORDER BY id FOR UPDATE"
                ))
                .bind(w.session.as_uuid())
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let tasks: Vec<Task> = rows.iter().map(task_from).collect::<StoreResult<_>>()?;
        let mut changed = Vec::new();
        for task in tasks {
            let stored = stored_workspace(&mut tx, task.id).await?;
            let Some(next) = workspace_change(stored.as_ref(), w, task.owner_session_id) else {
                continue;
            };
            sqlx::query(
                "INSERT INTO task_workspaces
                     (task_id, host, path, branch, explicit, pin_session, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (task_id) DO UPDATE
                    SET host = excluded.host, path = excluded.path, branch = excluded.branch,
                        explicit = excluded.explicit, pin_session = excluded.pin_session,
                        updated_at = excluded.updated_at",
            )
            .bind(task.id.as_uuid())
            .bind(&next.host)
            .bind(&next.path)
            .bind(&next.branch)
            .bind(next.explicit)
            .bind(next.pin_session.map(|s| s.as_uuid()))
            .bind(w.now)
            .execute(&mut *tx)
            .await?;
            invalidate_push(&mut tx, task.id, stored.as_ref(), &next, w.now).await?;
            let event = TaskEvent {
                id: Uuid::now_v7(),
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
            insert_event(&mut tx, &event, w.token).await?;
            changed.push(live_task(&mut tx, &task).await?);
        }
        tx.commit().await?;
        Ok(changed)
    }

    pub(super) async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        let row = sqlx::query(
            "SELECT host, path, branch, explicit, updated_at FROM task_workspaces
              WHERE task_id = $1",
        )
        .bind(task.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| {
            Ok(Workspace {
                host: r.try_get("host")?,
                path: r.try_get("path")?,
                branch: r.try_get("branch")?,
                explicit: r.try_get("explicit")?,
                updated_at: r.try_get("updated_at")?,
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
        let rows: Vec<Uuid> = sqlx::query_scalar(
            "SELECT w.task_id FROM task_workspaces w
               JOIN tasks t ON t.scope_id = w.scope_id AND t.id = w.task_id
              WHERE t.project_id = $1 AND w.host = $2
                AND (w.path = $3 OR w.branch = $4)
              ORDER BY w.task_id",
        )
        .bind(project.as_uuid())
        .bind(host)
        .bind(path)
        .bind(branch)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub(super) async fn record_push(&self, w: &PushWrite<'_>) -> StoreResult<Vec<TaskId>> {
        let mut tx = begin(&self.db).await?;
        // Several task rows: `TASK_LOCK` before any row lock.
        task_lock(&mut tx).await?;
        let mut ids: Vec<TaskId> = sqlx::query_scalar::<_, Uuid>(
            "UPDATE tasks
                SET pushed_branch = $2, pushed_head = $3, pushed_unpushed = $4, pushed_at = $5,
                    pushed_session = $1,
                    build_push_observed_at = CASE WHEN $7 THEN build_push_observed_at
                                                  ELSE $8 END
              WHERE owner_session_id = $1
                AND status IN ('planning', 'claimed', 'blocked', 'review', 'delivering')
                AND (NOT $7 OR pushed_branch IS NULL OR pushed_branch = $2)
                AND (pushed_at IS NULL OR pushed_session IS DISTINCT FROM $1
                     OR pushed_at <= $5)
                AND (pushed_moved_at IS NULL OR pushed_moved_at <= $8)
                AND (EXISTS (SELECT 1 FROM task_workspaces w
                              WHERE w.task_id = tasks.id AND w.branch = $2 AND w.path = $6)
                     OR (EXISTS (SELECT 1 FROM task_prs p
                                  WHERE p.task_id = tasks.id AND p.head_ref = $2)
                         AND NOT EXISTS (SELECT 1 FROM task_workspaces w
                                          WHERE w.task_id = tasks.id AND w.branch = $2
                                            AND w.path <> $6)))
              RETURNING id",
        )
        .bind(w.session.as_uuid())
        .bind(w.branch)
        .bind(w.head)
        .bind(w.unpushed)
        .bind(w.observed)
        .bind(w.path)
        .bind(w.watched)
        .bind(w.observed_server)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(TaskId::from)
        .collect();
        tx.commit().await?;
        ids.sort();
        Ok(ids)
    }

    pub(super) async fn task_push(&self, task: TaskId) -> StoreResult<Option<TaskPush>> {
        let row = sqlx::query(
            "SELECT pushed_session, pushed_branch, pushed_head, pushed_unpushed, pushed_at FROM tasks
              WHERE id = $1 AND pushed_head IS NOT NULL",
        )
        .bind(task.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.as_ref().map(push_from).transpose()
    }
}

pub(super) fn push_from(row: &sqlx::postgres::PgRow) -> StoreResult<TaskPush> {
    Ok(TaskPush {
        session: row.try_get::<Uuid, _>("pushed_session")?.into(),
        branch: row.try_get("pushed_branch")?,
        head: row.try_get("pushed_head")?,
        unpushed: row.try_get("pushed_unpushed")?,
        at: row.try_get("pushed_at")?,
    })
}
