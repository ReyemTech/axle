//! Advisory file reservations: a task's declared paths and the live reservations per project.

use std::collections::BTreeSet;

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{Actor, PrState, ProjectId, Task, TaskEvent, TaskEventKind};
use crate::store::{
    LiveReservation, PathsDeclaration, PathsDeclared, PrPathsRecorded, PrPathsWrite,
    ReservationSource, StoreResult, paths_note, paths_payload, pr_paths_note, pr_paths_payload,
};

use super::SqliteStore;
use super::common::{
    insert_event, insert_message, live_project, parse_text, pr_of, task_from, task_locked, ts,
    uuid_of,
};

/// The rule that makes a reservation live (`t` is the task, `r` the reservation, `?1` now): a
/// declared one while its declarer holds the task with a live lease; a PR one while the task's
/// linked PR is open and the task is not closed, whatever its lease.
macro_rules! live {
    () => {
        "((r.source = 'declared'
           AND t.status IN ('planning', 'claimed', 'blocked', 'review')
           AND (t.lease_expires_at IS NULL OR t.lease_expires_at > ?1)
           AND r.agent_id = t.owner_agent_id)
          OR (r.source = 'pr'
           AND t.status NOT IN ('done', 'cancelled')
           AND EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = t.id AND p.state = 'open')))"
    };
}

impl SqliteStore {
    pub(super) async fn declare_paths(
        &self,
        d: &PathsDeclaration<'_>,
    ) -> StoreResult<Option<PathsDeclared>> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(d.now);
        let row = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = ? AND owner_session_id = ?
               AND status IN ('planning', 'claimed', 'blocked', 'review')
               AND (lease_expires_at IS NULL OR lease_expires_at > ?)"
        ))
        .bind(d.task.to_string())
        .bind(d.session.to_string())
        .bind(&now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let task: Task = task_from(&row)?;
        let holder = task
            .owner_agent_id
            .expect("a held task has an owner agent")
            .to_string();
        let id = task.id.to_string();
        // An earlier holder's declared rows are not this holder's: drop them.
        sqlx::query(
            "DELETE FROM file_reservations
              WHERE task_id = ? AND source = 'declared' AND (agent_id IS NULL OR agent_id <> ?)",
        )
        .bind(&id)
        .bind(&holder)
        .execute(&mut *tx)
        .await?;
        let current: BTreeSet<String> = sqlx::query_scalar(
            "SELECT glob FROM file_reservations WHERE task_id = ? AND source = 'declared'",
        )
        .bind(&id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        let next: BTreeSet<String> = d.paths.iter().cloned().collect();
        let added: Vec<String> = next.difference(&current).cloned().collect();
        let removed: Vec<String> = current.difference(&next).cloned().collect();
        for glob in &removed {
            sqlx::query(
                "DELETE FROM file_reservations
                  WHERE task_id = ? AND source = 'declared' AND glob = ?",
            )
            .bind(&id)
            .bind(glob)
            .execute(&mut *tx)
            .await?;
        }
        for glob in &added {
            sqlx::query(
                "INSERT INTO file_reservations (task_id, source, glob, agent_id, declared_at)
                 VALUES (?, 'declared', ?, ?, ?)",
            )
            .bind(&id)
            .bind(glob)
            .bind(&holder)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }
        let paths: Vec<String> = next.into_iter().collect();
        if !added.is_empty() || !removed.is_empty() {
            let event = TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task.id,
                at: d.now,
                actor: d.actor,
                kind: TaskEventKind::PathsDeclared,
                note: Some(paths_note(&paths)),
                payload: Some(paths_payload(&paths, &added, &removed)),
            };
            insert_event(&mut tx, &event, d.token).await?;
        }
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
        let mut c = self.db.read().await?;
        // A folded project's id reads as its survivor's.
        let project = match project {
            Some(p) => Some(live_project(&mut c, p).await?.to_string()),
            None => None,
        };
        // No `file_reservations` column shares a name with a `tasks` one, so the task's
        // columns need no qualifier.
        let rows = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            ", r.source AS r_source, r.glob AS r_glob,
                    (SELECT p.number FROM task_prs p WHERE p.task_id = t.id
                      ORDER BY CASE p.state WHEN 'open' THEN 0 WHEN 'merged' THEN 1 ELSE 2 END,
                               p.linked_at DESC, p.url DESC
                      LIMIT 1) AS r_pr
               FROM file_reservations r JOIN tasks t ON t.id = r.task_id
              WHERE (?2 IS NULL OR t.project_id = ?2) AND ",
            live!(),
            " ORDER BY t.id, r.source, r.glob"
        ))
        .bind(ts::enc(now))
        .bind(&project)
        .fetch_all(&mut *c)
        .await?;
        let mut out: Vec<LiveReservation> = Vec::new();
        for r in rows {
            let task_id = uuid_of(r.try_get::<&str, _>("id")?)?;
            let source = parse_text(r.try_get::<&str, _>("r_source")?)?;
            let glob: String = r.try_get("r_glob")?;
            match out.last_mut() {
                Some(last) if last.task.id == task_id && last.source == source => {
                    last.paths.push(glob)
                }
                _ => out.push(LiveReservation {
                    task: task_from(&r)?,
                    source,
                    paths: vec![glob],
                    pr: match source {
                        ReservationSource::Pr => r.try_get("r_pr")?,
                        ReservationSource::Declared => None,
                    },
                }),
            }
        }
        Ok(out)
    }

    pub(super) async fn record_pr_paths(
        &self,
        w: &PrPathsWrite,
    ) -> StoreResult<Option<PrPathsRecorded>> {
        let mut tx = self.db.write().await?;
        let Some(task) = task_locked(&mut tx, w.task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if let Some(sha) = &w.head_sha {
            let pr = pr_of(&mut tx, w.task).await?;
            let current = pr.is_some_and(|p| {
                p.number == Some(w.number)
                    && p.state == PrState::Open
                    && p.head_sha.as_deref() == Some(sha.as_str())
            });
            if !current {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let id = task.id.to_string();
        // The head the last `pr_paths` event recorded (`None`: never, or cleared since).
        let last: Option<Option<String>> = sqlx::query_scalar(
            "SELECT json_extract(payload, '$.head_sha') FROM task_events
              WHERE task_id = ? AND kind = 'pr_paths'
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
        let current: BTreeSet<String> = sqlx::query_scalar(
            "SELECT glob FROM file_reservations WHERE task_id = ? AND source = 'pr'",
        )
        .bind(&id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        let next: BTreeSet<String> = w.paths.iter().cloned().collect();
        let changed = last.flatten() != w.head_sha || current != next;
        if !changed {
            tx.rollback().await?;
            return Ok(Some(PrPathsRecorded {
                task,
                paths: next.into_iter().collect(),
                changed,
            }));
        }
        for glob in current.difference(&next) {
            sqlx::query(
                "DELETE FROM file_reservations WHERE task_id = ? AND source = 'pr' AND glob = ?",
            )
            .bind(&id)
            .bind(glob)
            .execute(&mut *tx)
            .await?;
        }
        for glob in next.difference(&current) {
            sqlx::query(
                "INSERT INTO file_reservations (task_id, source, glob, agent_id, declared_at)
                 VALUES (?, 'pr', ?, NULL, ?)",
            )
            .bind(&id)
            .bind(glob)
            .bind(ts::enc(w.now))
            .execute(&mut *tx)
            .await?;
        }
        let event = TaskEvent {
            id: uuid::Uuid::now_v7(),
            task_id: task.id,
            at: w.now,
            actor: Actor::Human,
            kind: TaskEventKind::PrPaths,
            note: Some(pr_paths_note(w)),
            payload: Some(pr_paths_payload(w)),
        };
        insert_event(&mut tx, &event, None).await?;
        for note in &w.notes {
            insert_message(&mut tx, note, None).await?;
        }
        tx.commit().await?;
        Ok(Some(PrPathsRecorded {
            task,
            paths: next.into_iter().collect(),
            changed,
        }))
    }
}
