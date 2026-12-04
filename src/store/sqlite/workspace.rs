//! A task's workspace (branch, worktree, host) for resume.

use sqlx::{Row, SqliteConnection};

use crate::domain::{Task, TaskEvent, TaskEventKind, TaskId, Workspace};
use crate::store::{
    StoreResult, StoredWorkspace, WorkspaceWrite, workspace_change, workspace_payload,
};

use super::SqliteStore;
use super::common::{insert_event, live_agent, opt_uuid, task_from, ts};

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
}
