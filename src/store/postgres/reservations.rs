//! Advisory file reservations: a task's declared paths and the live reservations per project.

use std::collections::{BTreeSet, HashMap};

use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{Actor, PrState, ProjectId, Task, TaskEvent, TaskEventKind};
use crate::store::{
    LiveReservation, PathsDeclaration, PathsDeclared, PrPathsRecorded, PrPathsWrite,
    ReservationSource, StoreResult, paths_note, paths_payload, pr_paths_note, pr_paths_payload,
};

use super::PostgresStore;
use super::common::{
    begin, insert_event, insert_message, live_project, live_task, parse_text, prs_of, task_from,
    task_lock, task_locked,
};

/// The rule that makes a reservation live (`t` is the task, `r` the reservation, `$1` now): a
/// declared one while its declarer holds the task with a live lease; a PR one while its own PR
/// (`pr_repo`, `pr_number`) is linked to the task and open, and the task is not closed,
/// whatever its lease.
macro_rules! live {
    () => {
        "((r.source = 'declared'
           AND t.status IN ('planning', 'claimed', 'blocked', 'review')
           AND (t.lease_expires_at IS NULL OR t.lease_expires_at > $1)
           AND r.agent_id = t.owner_agent_id)
          OR (r.source = 'pr'
           AND t.status NOT IN ('done', 'cancelled')
           AND EXISTS (SELECT 1 FROM task_prs p
                       WHERE p.task_id = t.id AND p.repo = r.pr_repo
                         AND p.number = r.pr_number AND p.state = 'open')))"
    };
}

/// The project a reservation's files are in: a `pr` reservation's PR row's project (the
/// PR's repository's), else the task's.
macro_rules! res_project {
    () => {
        "COALESCE((SELECT pp.project_id FROM task_prs pp
                       WHERE r.source = 'pr' AND pp.task_id = t.id
                         AND pp.repo = r.pr_repo AND pp.number = r.pr_number),
                      t.project_id)"
    };
}

impl PostgresStore {
    pub(super) async fn declare_paths(
        &self,
        d: &PathsDeclaration<'_>,
    ) -> StoreResult<Option<PathsDeclared>> {
        // MERGE_LOCK shared first (`begin`), so a merge cannot fold the holder between the
        // read and the commit. One task row: no `TASK_LOCK` needed.
        let mut tx = begin(&self.db).await?;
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
        // One snapshot: the reservations and their tasks are read at one point in time, so
        // an entry never pairs a reservation with a later holder's task.
        let mut c = self.db.snapshot().await?;
        // A folded project's id reads as its survivor's.
        let project: Option<Uuid> = match project {
            Some(p) => Some(live_project(&mut c, p).await?.as_uuid()),
            None => None,
        };
        // The reservation rows without their task's columns: one task's row is read once
        // below, not once per glob.
        let rows = sqlx::query(concat!(
            "SELECT r.task_id AS r_task, r.source AS r_source, r.glob AS r_glob,
                    r.pr_repo AS r_repo, r.pr_number AS r_pr, ",
            res_project!(),
            " AS r_project
               FROM file_reservations r JOIN tasks t ON t.id = r.task_id
              WHERE ($2::uuid IS NULL OR ",
            res_project!(),
            " = $2) AND ",
            live!(),
            " ORDER BY t.id, r.source, r.pr_repo, r.pr_number, r.glob"
        ))
        .bind(now)
        .bind(project)
        .fetch_all(&mut *c)
        .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids: Vec<Uuid> = rows
            .iter()
            .map(|r| r.try_get::<Uuid, _>("r_task"))
            .collect::<Result<_, _>>()?;
        ids.dedup();
        let tasks: HashMap<Uuid, Task> = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE id = ANY($1)"
        ))
        .bind(&ids)
        .fetch_all(&mut *c)
        .await?
        .iter()
        .map(|r| task_from(r).map(|t| (t.id.as_uuid(), t)))
        .collect::<StoreResult<_>>()?;
        // One entry per task, source and (for `pr`) PR.
        let mut out: Vec<LiveReservation> = Vec::new();
        let mut last_repo = String::new();
        for r in rows {
            let task_id: Uuid = r.try_get("r_task")?;
            let source = parse_text(r.try_get::<&str, _>("r_source")?)?;
            let glob: String = r.try_get("r_glob")?;
            let repo: String = r.try_get("r_repo")?;
            let pr: Option<i64> = match source {
                ReservationSource::Pr => Some(r.try_get("r_pr")?),
                ReservationSource::Declared => None,
            };
            match out.last_mut() {
                Some(last)
                    if last.task.id.as_uuid() == task_id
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
                        project_id: r.try_get::<Uuid, _>("r_project")?.into(),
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
        let mut tx = begin(&self.db).await?;
        task_lock(&mut tx).await?;
        let Some(task) = task_locked(&mut tx, w.task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if let Some(sha) = &w.head_sha {
            // Any open PR of the task's stack reserves its own files, at the head read.
            let open = prs_of(&mut tx, w.task).await?.into_iter().any(|p| {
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
        let id = task.id.as_uuid();
        // The head the last `pr_paths` event of this PR recorded (`None`: never, or cleared
        // since), and whether its list was listed (an event from before `listed` was not).
        // An event from before stacks names no repo: it was the task's one PR's.
        let last: Option<(Option<String>, bool)> = sqlx::query_as(
            "SELECT payload->>'head_sha',
                    COALESCE(payload->>'listed', 'false') = 'true'
               FROM task_events
              WHERE task_id = $1 AND kind = 'pr_paths'
                AND payload->>'number' = $2::text
                AND COALESCE(payload->>'repo', $3) = $3
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(id)
        .bind(w.number)
        .bind(&w.repo)
        .fetch_optional(&mut *tx)
        .await?;
        let current: BTreeSet<String> = sqlx::query_scalar(
            "SELECT glob FROM file_reservations
              WHERE task_id = $1 AND source = 'pr' AND pr_repo = $2 AND pr_number = $3",
        )
        .bind(id)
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
            let task = live_task(&mut tx, &task).await?;
            tx.rollback().await?;
            return Ok(Some(PrPathsRecorded {
                task,
                paths: next.into_iter().collect(),
                changed,
            }));
        }
        let removed: Vec<String> = current.difference(&next).cloned().collect();
        let added: Vec<String> = next.difference(&current).cloned().collect();
        sqlx::query(
            "DELETE FROM file_reservations
              WHERE task_id = $1 AND source = 'pr' AND glob = ANY($2)
                AND pr_repo = $3 AND pr_number = $4",
        )
        .bind(id)
        .bind(&removed)
        .bind(&w.repo)
        .bind(w.number)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO file_reservations
                    (task_id, source, glob, agent_id, declared_at, pr_repo, pr_number)
             SELECT $1, 'pr', g, NULL, $3, $4, $5 FROM UNNEST($2::text[]) AS g",
        )
        .bind(id)
        .bind(&added)
        .bind(w.now)
        .bind(&w.repo)
        .bind(w.number)
        .execute(&mut *tx)
        .await?;
        let event = TaskEvent {
            id: Uuid::now_v7(),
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
        let task = live_task(&mut tx, &task).await?;
        tx.commit().await?;
        Ok(Some(PrPathsRecorded {
            task,
            paths: next.into_iter().collect(),
            changed,
        }))
    }
}
