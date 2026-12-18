//! Advisory file reservations: a task's declared paths and the live reservations per project.

use std::collections::{BTreeSet, HashMap};

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{Actor, PrState, ProjectId, Task, TaskEvent, TaskEventKind, TaskId};
use crate::store::{
    LiveReservation, PathsDeclaration, PathsDeclared, PrPathsRecorded, PrPathsWrite,
    ReservationSource, StoreResult, paths_note, paths_payload, pr_paths_note, pr_paths_payload,
};

use super::SqliteStore;
use super::common::{
    insert_event, insert_message, live_project, parse_text, prs_of, task_from, task_locked, ts,
    uuid_of,
};

/// The rule that makes a reservation live (`t` is the task, `r` the reservation, `?1` the
/// scope, `?2` now): a declared one while its declarer holds the task with a live lease; a PR
/// one while its own PR (`pr_repo`, `pr_number`) is linked to the task and open, and the task
/// is not closed, whatever its lease.
macro_rules! live {
    () => {
        "((r.source = 'declared'
           AND t.status IN ('planning', 'claimed', 'blocked', 'review')
           AND (t.lease_expires_at IS NULL OR t.lease_expires_at > ?2)
           AND r.agent_id = t.owner_agent_id)
          OR (r.source = 'pr'
           AND t.status NOT IN ('done', 'cancelled')
           AND EXISTS (SELECT 1 FROM task_prs p
                       WHERE p.scope_id = ?1 AND p.task_id = t.id AND p.repo = r.pr_repo
                         AND p.number = r.pr_number AND p.state = 'open')))"
    };
}

/// The project a reservation's files are in: a `pr` reservation's PR row's project (the
/// PR's repository's), else the task's.
macro_rules! res_project {
    () => {
        "COALESCE((SELECT pp.project_id FROM task_prs pp
                       WHERE pp.scope_id = ?1 AND r.source = 'pr' AND pp.task_id = t.id
                         AND pp.repo = r.pr_repo AND pp.number = r.pr_number),
                      t.project_id)"
    };
}

impl SqliteStore {
    pub(super) async fn declare_paths(
        &self,
        d: &PathsDeclaration<'_>,
    ) -> StoreResult<Option<PathsDeclared>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let now = ts::enc(d.now);
        let row = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE scope_id = ?1 AND id = ?2 AND owner_session_id = ?3
               AND status IN ('planning', 'claimed', 'blocked', 'review')
               AND (lease_expires_at IS NULL OR lease_expires_at > ?4)"
        ))
        .bind(in_scope)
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
              WHERE scope_id = ?1 AND task_id = ?2 AND source = 'declared' AND (agent_id IS NULL
                OR agent_id <> ?3)",
        )
        .bind(in_scope)
        .bind(&id)
        .bind(&holder)
        .execute(&mut *tx)
        .await?;
        let current: BTreeSet<String> = sqlx::query_scalar(
            "SELECT glob FROM file_reservations WHERE scope_id = ?1 AND task_id = ?2
             AND source = 'declared'",
        )
        .bind(in_scope)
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
                  WHERE scope_id = ?1 AND task_id = ?2 AND source = 'declared' AND glob = ?3",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(glob)
            .execute(&mut *tx)
            .await?;
        }
        for glob in &added {
            sqlx::query(
                "INSERT INTO file_reservations (scope_id, task_id, source, glob, agent_id,
                                                declared_at)
                 VALUES (?1, ?2, 'declared', ?3, ?4, ?5)",
            )
            .bind(in_scope)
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
            insert_event(&mut tx, in_scope, &event, d.token).await?;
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
        let in_scope = self.db.scope();
        // One snapshot: the reservations and their tasks are read at one point in time, so
        // an entry never pairs a reservation with a later holder's task.
        let mut c = self.db.snapshot().await?;
        // A folded project's id reads as its survivor's.
        let project = match project {
            Some(p) => Some(live_project(&mut c, in_scope, p).await?.to_string()),
            None => None,
        };
        // The reservation rows without their task's columns: one task's row is read once
        // below, not once per glob.
        let rows = sqlx::query(concat!(
            "SELECT r.task_id AS r_task, r.source AS r_source, r.glob AS r_glob,
                    r.pr_repo AS r_repo, r.pr_number AS r_pr, ",
            res_project!(),
            " AS r_project
               FROM file_reservations r JOIN tasks t ON t.scope_id = ?1 AND t.id = r.task_id
              WHERE r.scope_id = ?1 AND (?3 IS NULL OR ",
            res_project!(),
            " = ?3) AND ",
            live!(),
            " ORDER BY t.id, r.source, r.pr_repo, r.pr_number, r.glob"
        ))
        .bind(in_scope)
        .bind(ts::enc(now))
        .bind(&project)
        .fetch_all(&mut *c)
        .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids: Vec<&str> = rows
            .iter()
            .map(|r| r.try_get::<&str, _>("r_task"))
            .collect::<Result<_, _>>()?;
        ids.dedup();
        let tasks: HashMap<TaskId, Task> = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE scope_id = ?1 AND id IN (SELECT value FROM json_each(?2))"
        ))
        .bind(in_scope)
        .bind(serde_json::Value::from(ids).to_string())
        .fetch_all(&mut *c)
        .await?
        .iter()
        .map(|r| task_from(r).map(|t| (t.id, t)))
        .collect::<StoreResult<_>>()?;
        // One entry per task, source and (for `pr`) PR.
        let mut out: Vec<LiveReservation> = Vec::new();
        let mut last_repo = String::new();
        for r in rows {
            let task_id = uuid_of(r.try_get::<&str, _>("r_task")?)?;
            let source = parse_text(r.try_get::<&str, _>("r_source")?)?;
            let glob: String = r.try_get("r_glob")?;
            let repo: String = r.try_get("r_repo")?;
            let pr: Option<i64> = match source {
                ReservationSource::Pr => Some(r.try_get("r_pr")?),
                ReservationSource::Declared => None,
            };
            match out.last_mut() {
                Some(last)
                    if last.task.id == task_id
                        && last.source == source
                        && last.pr == pr
                        && last_repo == repo =>
                {
                    last.paths.push(glob)
                }
                _ => {
                    // A task gone between the two reads has no reservations left.
                    let Some(task) = tasks.get(&task_id) else {
                        continue;
                    };
                    last_repo = repo;
                    out.push(LiveReservation {
                        task: task.clone(),
                        source,
                        paths: vec![glob],
                        pr,
                        project_id: uuid_of(r.try_get::<&str, _>("r_project")?)?,
                    })
                }
            }
        }
        Ok(out)
    }

    pub(super) async fn record_pr_paths(
        &self,
        w: &PrPathsWrite,
    ) -> StoreResult<Option<PrPathsRecorded>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let Some(task) = task_locked(&mut tx, in_scope, w.task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if let Some(sha) = &w.head_sha {
            // Any open PR of the task's stack reserves its own files, at the head read.
            let open = prs_of(&mut tx, in_scope, w.task)
                .await?
                .into_iter()
                .any(|p| {
                    p.repo == w.repo
                        && p.number == Some(w.number)
                        && p.state == PrState::Open
                        && p.head_sha.as_deref() == Some(sha.as_str())
                });
            if !open {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let id = task.id.to_string();
        // The head the last `pr_paths` event of this PR recorded (`None`: never, or cleared
        // since), and whether its list was listed (an event from before `listed` was not).
        // An event from before stacks names no repo: it was the task's one PR's.
        let last: Option<(Option<String>, bool)> = sqlx::query_as(
            "SELECT json_extract(payload, '$.head_sha'),
                    COALESCE(json_extract(payload, '$.listed'), 0) = 1
               FROM task_events
              WHERE scope_id = ?1 AND task_id = ?2 AND kind = 'pr_paths'
                AND json_extract(payload, '$.number') = ?3
                AND COALESCE(json_extract(payload, '$.repo'), ?4) = ?4
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(in_scope)
        .bind(&id)
        .bind(w.number)
        .bind(&w.repo)
        .fetch_optional(&mut *tx)
        .await?;
        let current: BTreeSet<String> = sqlx::query_scalar(
            "SELECT glob FROM file_reservations
              WHERE scope_id = ?1 AND task_id = ?2 AND source = 'pr' AND pr_repo = ?3
                AND pr_number = ?4",
        )
        .bind(in_scope)
        .bind(&id)
        .bind(&w.repo)
        .bind(w.number)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        let next: BTreeSet<String> = w.paths.iter().cloned().collect();
        let (last_head, last_listed) = last.unwrap_or((None, false));
        let changed = last_head != w.head_sha || current != next || (w.listed && !last_listed);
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
                "DELETE FROM file_reservations
                  WHERE scope_id = ?1 AND task_id = ?2 AND source = 'pr' AND glob = ?3
                    AND pr_repo = ?4 AND pr_number = ?5",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(glob)
            .bind(&w.repo)
            .bind(w.number)
            .execute(&mut *tx)
            .await?;
        }
        for glob in next.difference(&current) {
            sqlx::query(
                "INSERT INTO file_reservations
                        (scope_id, task_id, source, glob, agent_id, declared_at, pr_repo, pr_number)
                 VALUES (?1, ?2, 'pr', ?3, NULL, ?4, ?5, ?6)",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(glob)
            .bind(ts::enc(w.now))
            .bind(&w.repo)
            .bind(w.number)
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
        insert_event(&mut tx, in_scope, &event, None).await?;
        for note in &w.notes {
            insert_message(&mut tx, in_scope, note, None).await?;
        }
        tx.commit().await?;
        Ok(Some(PrPathsRecorded {
            task,
            paths: next.into_iter().collect(),
            changed,
        }))
    }
}
