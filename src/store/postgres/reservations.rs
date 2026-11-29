//! Advisory file reservations: a task's declared paths and the live reservations per project.

use std::collections::BTreeSet;

use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{ProjectId, Task, TaskEvent, TaskEventKind};
use crate::store::{
    LiveReservation, PathsDeclaration, PathsDeclared, StoreResult, paths_note, paths_payload,
};

use super::PostgresStore;
use super::common::{begin, insert_event, live_project, live_task, parse_text, task_from};

/// The rule that makes a reservation live (`t` is the task, `r` the reservation, `$1` now).
macro_rules! live {
    () => {
        "t.status IN ('planning', 'claimed', 'blocked', 'review')
         AND (t.lease_expires_at IS NULL OR t.lease_expires_at > $1)
         AND r.agent_id = t.owner_agent_id"
    };
}

impl PostgresStore {
    pub(super) async fn declare_paths(
        &self,
        d: &PathsDeclaration<'_>,
    ) -> StoreResult<Option<PathsDeclared>> {
        // MERGE_LOCK shared first (`begin`), so a merge cannot fold the holder between the
        // read and the commit. One task row: no `TASK_LOCK` needed.
        let mut tx = begin(&self.pool).await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = $1 AND owner_session_id = $2
               AND status IN ('planning', 'claimed', 'blocked', 'review')
               AND (lease_expires_at IS NULL OR lease_expires_at > $3)
             FOR UPDATE"
        ))
        .bind(d.task.as_uuid())
        .bind(d.session.as_uuid())
        .bind(d.now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let task: Task = task_from(&row)?;
        let holder = task
            .owner_agent_id
            .expect("a held task has an owner agent")
            .as_uuid();
        let id = task.id.as_uuid();
        // An earlier holder's declared rows are not this holder's: drop them.
        sqlx::query(
            "DELETE FROM file_reservations
              WHERE task_id = $1 AND source = 'declared'
                AND (agent_id IS NULL OR agent_id <> $2)",
        )
        .bind(id)
        .bind(holder)
        .execute(&mut *tx)
        .await?;
        let current: BTreeSet<String> = sqlx::query_scalar(
            "SELECT glob FROM file_reservations WHERE task_id = $1 AND source = 'declared'",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        let next: BTreeSet<String> = d.paths.iter().cloned().collect();
        let added: Vec<String> = next.difference(&current).cloned().collect();
        let removed: Vec<String> = current.difference(&next).cloned().collect();
        sqlx::query(
            "DELETE FROM file_reservations
              WHERE task_id = $1 AND source = 'declared' AND glob = ANY($2)",
        )
        .bind(id)
        .bind(&removed)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO file_reservations (task_id, source, glob, agent_id, declared_at)
             SELECT $1, 'declared', g, $3, $4 FROM UNNEST($2::text[]) AS g",
        )
        .bind(id)
        .bind(&added)
        .bind(holder)
        .bind(d.now)
        .execute(&mut *tx)
        .await?;
        let paths: Vec<String> = next.into_iter().collect();
        if !added.is_empty() || !removed.is_empty() {
            let event = TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at: d.now,
                actor: d.actor,
                kind: TaskEventKind::PathsDeclared,
                note: Some(paths_note(&paths)),
                payload: Some(paths_payload(&paths, &added, &removed)),
            };
            insert_event(&mut tx, &event, d.token).await?;
        }
        let task = live_task(&mut tx, &task).await?;
        tx.commit().await?;
        Ok(Some(PathsDeclared {
            task,
            paths,
            added,
            removed,
        }))
    }

    pub(super) async fn live_reservations(
        &self,
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<LiveReservation>> {
        let mut c = self.pool.acquire().await?;
        // A folded project's id reads as its survivor's.
        let project: Option<Uuid> = match project {
            Some(p) => Some(live_project(&mut c, p).await?.as_uuid()),
            None => None,
        };
        // No `file_reservations` column shares a name with a `tasks` one, so the task's
        // columns need no qualifier.
        let rows = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            ", r.source AS r_source, r.glob AS r_glob
               FROM file_reservations r JOIN tasks t ON t.id = r.task_id
              WHERE ($2::uuid IS NULL OR t.project_id = $2) AND ",
            live!(),
            " ORDER BY t.id, r.source, r.glob"
        ))
        .bind(now)
        .bind(project)
        .fetch_all(&mut *c)
        .await?;
        let mut out: Vec<LiveReservation> = Vec::new();
        for r in rows {
            let task_id: Uuid = r.try_get("id")?;
            let source = parse_text(r.try_get::<&str, _>("r_source")?)?;
            let glob: String = r.try_get("r_glob")?;
            match out.last_mut() {
                Some(last) if last.task.id.as_uuid() == task_id && last.source == source => {
                    last.paths.push(glob)
                }
                _ => out.push(LiveReservation {
                    task: task_from(&r)?,
                    source,
                    paths: vec![glob],
                }),
            }
        }
        Ok(out)
    }
}
