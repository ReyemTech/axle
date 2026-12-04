//! Delivery: per-project stage settings, PR links, completion and stage moves.

use std::sync::LazyLock;

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::delivery::stages::{CompletionTarget, STAGE_RANK_SQL, completion_target};
use crate::domain::{
    Actor, DeliverySignal, DeliveryStage, ProjectDelivery, ProjectId, Task, TaskId, TaskPr,
    TaskStageRow, TaskStatus, TokenId,
};
use crate::store::{
    CompleteRequest, Completed, DeliveringRow, Finished, LinkOutcome, LinkPrRequest,
    LinkedTransition, NewTaskPr, SignalInsert, StageMove, StageMoved, StagesApplied, StoreError,
    StoreResult, TransitionRequest, Transitioned, UnblockRule, completion_event, finished_by,
    link_applies, link_refusal, linked_at_position, marked_done_event, move_delivers,
    pr_linked_event, pr_unlinked_event, push_moved, stacks, stage_delivered_event,
    stage_reached_event, stages_delivered_event,
};

use super::SqliteStore;
use super::common::{
    child_states, delivery_from, follow_children, insert_event, live_project, opt_uuid, own_stage,
    parse_text, pr_from, pr_of, project_stages, prs_of, record_event, record_event_into, task_from,
    task_locked, transition_in, ts, unblock_done, upsert_delivery, uuid_of,
};

/// A project's `delivering` tasks, deepest first (most ancestors), then by `(created_at,
/// id)`: children always come before their parents. Binds: project.
const DELIVERING_LEAF_FIRST_SQL: &str = "WITH RECURSIVE chain(id, up, depth) AS (
         SELECT id, parent_id, 0 FROM tasks WHERE project_id = ?1 AND status = 'delivering'
         UNION ALL
         SELECT c.id, t.parent_id, c.depth + 1 FROM chain c JOIN tasks t ON t.id = c.up)
     SELECT c.id FROM chain c JOIN tasks t ON t.id = c.id
      GROUP BY c.id, t.created_at
      ORDER BY MAX(c.depth) DESC, t.created_at, c.id";

/// `unlink_pr`'s guarded write; `delivery_stage` clears when the last PR goes. The task's
/// own stage (its `task_stages`) must be before `merged`. Binds: at, id, last.
const UNLINK_SQL: &str = concat!(
    "UPDATE tasks SET delivery_stage = CASE WHEN ?3 THEN NULL ELSE delivery_stage END,
            version = version + 1, updated_at = ?1
      WHERE id = ?2 AND status NOT IN ('done', 'cancelled', 'delivering')
        AND NOT EXISTS (SELECT 1 FROM task_stages s
                         WHERE s.task_id = tasks.id
                           AND s.stage IN ('merged', 'released', 'deployed'))
        AND EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id)
      RETURNING ",
    task_cols!()
);

/// The other task that holds `pr` (by URL, or by repo and number).
async fn pr_owner(
    conn: &mut SqliteConnection,
    pr: &NewTaskPr,
    except: TaskId,
) -> StoreResult<Option<TaskId>> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT task_id FROM task_prs
          WHERE task_id <> ?1 AND (url = ?2 OR (repo = ?3 AND number = ?4))
          LIMIT 1",
    )
    .bind(except.to_string())
    .bind(&pr.url)
    .bind(&pr.repo)
    .bind(pr.number)
    .fetch_optional(&mut *conn)
    .await?;
    owner.as_deref().map(uuid_of).transpose()
}

/// Inserts the task's PR row unless the PR (or a row for the task) already exists; whether
/// it was inserted.
async fn insert_pr(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
    pr: &NewTaskPr,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO task_prs (scope_id, task_id, project_id, repo, number, url, linked_by,
                               linked_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT DO NOTHING",
    )
    .bind(in_scope)
    .bind(task.id.to_string())
    .bind(task.project_id.to_string())
    .bind(&pr.repo)
    .bind(pr.number)
    .bind(&pr.url)
    .bind(pr.linked_by.as_str())
    .bind(ts::enc(now))
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Records that the task reached `stage` at `at`, once.
async fn insert_stage(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    stage: DeliveryStage,
    at: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO task_stages (scope_id, task_id, stage, reached_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(stage.as_str())
    .bind(ts::enc(at))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Drops the `pr` file reservations of `pr`, a PR unlinked from `task`; its other PRs
/// keep theirs.
async fn drop_pr_reservations(
    conn: &mut SqliteConnection,
    task: TaskId,
    pr: &TaskPr,
) -> StoreResult<()> {
    let Some(number) = pr.number else {
        return Ok(());
    };
    sqlx::query(
        "DELETE FROM file_reservations
          WHERE task_id = ? AND source = 'pr' AND pr_repo = ? AND pr_number = ?",
    )
    .bind(task.to_string())
    .bind(&pr.repo)
    .bind(number)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `link_pr` inside its write transaction; the caller commits only `Linked`.
async fn link_locked(
    conn: &mut SqliteConnection,
    in_scope: &str,
    req: &LinkPrRequest,
) -> StoreResult<LinkOutcome> {
    let Some(task) = task_locked(conn, req.task).await? else {
        return Ok(LinkOutcome::NotFound);
    };
    let stack = prs_of(conn, task.id).await?;
    let own = own_stage(conn, task.id).await?;
    if let Some(refused) = link_refusal(&task, &stack, own, req) {
        return Ok(refused);
    }
    if let Some(owner) = pr_owner(conn, &req.pr, task.id).await? {
        return Ok(LinkOutcome::TakenBy(owner));
    }
    if !insert_pr(conn, in_scope, &task, &req.pr, req.now).await? {
        return Err(StoreError::Corrupt(format!("PR {} conflicts", req.pr.url)));
    }
    let after = prs_of(conn, task.id).await?;
    let updated = sqlx::query(concat!(
        "UPDATE tasks SET delivery_stage = COALESCE(delivery_stage, 'in_pr'),
                version = version + 1, updated_at = ?
          WHERE id = ?
          RETURNING ",
        task_cols!()
    ))
    .bind(ts::enc(req.now))
    .bind(task.id.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let mut updated = task_from(&updated)?;
    insert_stage(conn, in_scope, task.id, DeliveryStage::InPr, req.now).await?;
    let event = pr_linked_event(task.id, &req.pr.url, req.actor, req.now);
    record_event(conn, in_scope, &updated, &event, req.token).await?;
    if updated.status == TaskStatus::Delivering {
        // A delivering parent now also follows its own PR (forward only).
        let moved = follow_children(
            conn,
            task.id,
            task.project_id,
            updated.delivery_stage,
            &event,
        )
        .await?;
        if let Some((p, ev)) = moved {
            record_event(conn, in_scope, &p, &ev, req.token).await?;
            updated = p;
        }
    }
    let (position, of) = linked_at_position(&after, &req.pr.url);
    Ok(LinkOutcome::Linked {
        task: updated,
        position,
        of,
    })
}

/// `advance_stage`'s forward-only move of a task the parent rule does not drive: writes the
/// stage and, when `deliver` (a delivering leaf at the last stage), finishes the task.
/// Binds: at, id, stage, stage rank, deliver.
static ADVANCE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks
            SET delivery_stage = ?3,
                status = CASE WHEN ?5 AND status = 'delivering' THEN 'done' ELSE status END,
                done_at = CASE WHEN ?5 AND status = 'delivering' THEN ?1 ELSE done_at END,
                version = version + 1, updated_at = ?1
          WHERE id = ?2 AND status NOT IN ('done', 'cancelled') AND {STAGE_RANK_SQL} < ?4
          RETURNING {}",
        task_cols!()
    )
});

/// Records a stage of `m` on its task, once: `m.to` with the signal and detail, or an implied
/// stage (signal only).
async fn insert_moved_stage(
    conn: &mut SqliteConnection,
    in_scope: &str,
    m: &StageMove,
    stage: DeliveryStage,
) -> StoreResult<()> {
    let implied = stage != m.to;
    sqlx::query(
        "INSERT INTO task_stages (scope_id, task_id, stage, reached_at, implied, signal_id, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
    .bind(in_scope)
    .bind(m.task.to_string())
    .bind(stage.as_str())
    .bind(ts::enc(m.now))
    .bind(implied)
    .bind(m.signal_id.map(|s| s.to_string()))
    .bind(if implied {
        None
    } else {
        m.detail.as_ref().map(|d| d.to_string())
    })
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `advance_stage` inside its write transaction; the caller commits only `Some`.
async fn advance_locked(
    conn: &mut SqliteConnection,
    in_scope: &str,
    m: &StageMove,
) -> StoreResult<Option<StageMoved>> {
    let Some(task) = task_locked(conn, m.task).await? else {
        return Ok(None);
    };
    // Forward only, against the task's own stage (see `ParentState`).
    if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled)
        || own_stage(conn, task.id).await? >= Some(m.to)
    {
        return Ok(None);
    }
    let has_children = !child_states(conn, task.id).await?.is_empty();
    // A delivering parent shows its derived minimum; the parent rule moves it below.
    let parent_rule = task.status == TaskStatus::Delivering && has_children;
    let updated = if parent_rule {
        sqlx::query(concat!(
            "UPDATE tasks SET version = version + 1, updated_at = ?1
              WHERE id = ?2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(ts::enc(m.now))
        .bind(task.id.to_string())
        .fetch_optional(&mut *conn)
        .await?
    } else {
        let stages = project_stages(conn, task.project_id).await?;
        sqlx::query(ADVANCE_SQL.as_str())
            .bind(ts::enc(m.now))
            .bind(task.id.to_string())
            .bind(m.to.as_str())
            .bind(i64::from(m.to.rank()))
            .bind(move_delivers(&stages, task.status, has_children, m.to))
            .fetch_optional(&mut *conn)
            .await?
    };
    let Some(mut updated) = updated.as_ref().map(task_from).transpose()? else {
        return Ok(None);
    };
    for &stage in &m.implied {
        insert_moved_stage(conn, in_scope, m, stage).await?;
    }
    insert_moved_stage(conn, in_scope, m, m.to).await?;
    let reached = stage_reached_event(m);
    let delivered = updated.status == TaskStatus::Done;
    let mut moved = Vec::new();
    let mut children_complete = if delivered {
        insert_event(conn, in_scope, &reached, m.token).await?;
        record_event_into(
            conn,
            in_scope,
            &updated,
            &stage_delivered_event(m),
            m.token,
            &mut moved,
        )
        .await?
    } else {
        record_event_into(conn, in_scope, &updated, &reached, m.token, &mut moved).await?
    };
    if parent_rule {
        let own = follow_children(
            conn,
            task.id,
            task.project_id,
            updated.delivery_stage,
            &reached,
        )
        .await?;
        if let Some((p, ev)) = own {
            let closed = record_event_into(conn, in_scope, &p, &ev, m.token, &mut moved).await?;
            children_complete.extend(closed);
            updated = p;
        }
    }
    let ancestors: Vec<Task> = moved.into_iter().filter(|t| t.id != updated.id).collect();
    let mut finished = vec![updated.clone()];
    finished.extend(ancestors.iter().cloned());
    let unblocked = unblock_done(
        conn, in_scope, &finished, m.now, m.actor, m.token, m.unblock,
    )
    .await?;
    Ok(Some(StageMoved {
        delivered: updated.status == TaskStatus::Done,
        children_complete,
        task: updated,
        unblocked,
        ancestors,
    }))
}

fn stage_row_from(row: &SqliteRow) -> StoreResult<TaskStageRow> {
    let detail: Option<&str> = row.try_get("detail")?;
    Ok(TaskStageRow {
        task_id: uuid_of(row.try_get("task_id")?)?,
        stage: parse_text(row.try_get("stage")?)?,
        reached_at: ts::dec(row.try_get("reached_at")?)?,
        implied: row.try_get("implied")?,
        signal_id: opt_uuid(row, "signal_id")?,
        detail: detail
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| StoreError::Corrupt(format!("stage detail: {e}")))?,
    })
}

async fn apply_project_delivery(
    conn: &mut SqliteConnection,
    in_scope: &str,
    d: &ProjectDelivery,
    token: Option<TokenId>,
    unblock: Option<UnblockRule>,
) -> StoreResult<StagesApplied> {
    // Children before parents (the same order as the Postgres store, which locks in it).
    let delivering: Vec<String> = sqlx::query_scalar(DELIVERING_LEAF_FIRST_SQL)
        .bind(d.project_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
    let (mut moved, mut finished) = (Vec::new(), Vec::new());
    for id in &delivering {
        let id: TaskId = uuid_of(id)?;
        let state = DeliveringRow {
            task: id,
            stage: own_stage(conn, id).await?,
            has_pr: pr_of(conn, id).await?.is_some(),
            children: child_states(conn, id).await?,
        };
        if !finished_by(&d.stages, &state) {
            continue;
        }
        let done = sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = ?1, version = version + 1, updated_at = ?1
              WHERE id = ?2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(ts::enc(d.updated_at))
        .bind(state.task.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        if let Some(task) = done {
            let event = stages_delivered_event(task.id, d);
            push_moved(&mut moved, task.clone());
            let mut ancestors = Vec::new();
            let closed =
                record_event_into(conn, in_scope, &task, &event, token, &mut ancestors).await?;
            for a in &ancestors {
                push_moved(&mut moved, a.clone());
            }
            finished.push(Finished {
                task,
                children_complete: closed,
                ancestors,
            });
        }
    }
    let unblocked = unblock_done(
        conn,
        in_scope,
        &moved,
        d.updated_at,
        Actor::Human,
        token,
        unblock,
    )
    .await?;
    Ok(StagesApplied {
        stages: d.stages.clone(),
        moved,
        finished,
        unblocked,
    })
}

impl SqliteStore {
    pub(super) async fn get_project_delivery(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<ProjectDelivery>> {
        sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery
             WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)"
        ))
        .bind(project.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(delivery_from)
        .transpose()
    }

    pub(super) async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>> {
        sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery ORDER BY project_id"
        ))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(delivery_from)
        .collect()
    }

    pub(super) async fn set_project_delivery(
        &self,
        d: &ProjectDelivery,
        token: Option<TokenId>,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // A project folded by a merge stores its settings on the project it moved into.
        let d = &ProjectDelivery {
            project_id: live_project(&mut tx, d.project_id).await?,
            ..d.clone()
        };
        upsert_delivery(&mut tx, in_scope, d).await?;
        let applied = apply_project_delivery(&mut tx, in_scope, d, token, unblock).await?;
        tx.commit().await?;
        Ok(applied)
    }

    pub(super) async fn reconcile_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, project).await?;
        let Some(mut delivery) = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE project_id = ?"
        ))
        .bind(project.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(delivery_from)
        .transpose()?
        else {
            tx.rollback().await?;
            return Ok(StagesApplied::default());
        };
        delivery.updated_at = now;
        let applied = apply_project_delivery(&mut tx, in_scope, &delivery, None, unblock).await?;
        tx.commit().await?;
        Ok(applied)
    }

    pub(super) async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let outcome = link_locked(&mut tx, in_scope, req).await?;
        if matches!(outcome, LinkOutcome::Linked { .. }) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(outcome)
    }

    pub(super) async fn link_pr_and_transition(
        &self,
        link: &LinkPrRequest,
        req: &TransitionRequest,
    ) -> StoreResult<LinkedTransition> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let outcome = link_locked(&mut tx, in_scope, link).await?;
        if !link_applies(&outcome) {
            tx.rollback().await?;
            return Ok(LinkedTransition::LinkRefused(outcome));
        }
        let Some(transitioned) = transition_in(&mut tx, in_scope, req, None).await? else {
            // The link is rolled back with the transition that did not apply.
            tx.rollback().await?;
            return Ok(LinkedTransition::Missed);
        };
        tx.commit().await?;
        Ok(LinkedTransition::Applied {
            link: outcome,
            transitioned,
        })
    }

    pub(super) async fn unlink_pr(
        &self,
        task: TaskId,
        url: &str,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let stack = prs_of(&mut tx, task).await?;
        let Some(previous) = stack.iter().find(|p| p.url == url).cloned() else {
            tx.rollback().await?;
            return Ok(None);
        };
        let updated = sqlx::query(UNLINK_SQL)
            .bind(ts::enc(now))
            .bind(task.to_string())
            .bind(stack.len() == 1)
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(task_from)
            .transpose()?;
        let Some(updated) = updated else {
            tx.rollback().await?;
            return Ok(None);
        };
        sqlx::query("DELETE FROM task_prs WHERE task_id = ? AND url = ?")
            .bind(task.to_string())
            .bind(url)
            .execute(&mut *tx)
            .await?;
        drop_pr_reservations(&mut tx, task, &previous).await?;
        let event = pr_unlinked_event(task, &previous, actor, now);
        record_event(&mut tx, in_scope, &updated, &event, token).await?;
        tx.commit().await?;
        Ok(Some(previous))
    }

    pub(super) async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        let mut conn = self.db.read().await?;
        pr_of(&mut conn, task).await
    }

    pub(super) async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        let listed =
            serde_json::to_string(&tasks.iter().map(|i| i.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        let rows = sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE task_id IN (SELECT value FROM json_each(?)) ORDER BY task_id"
        ))
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(pr_from)
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(stacks(rows))
    }

    pub(super) async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        let mut rows = sqlx::query(
            "SELECT task_id, stage, reached_at, implied, signal_id, detail
               FROM task_stages WHERE task_id = ?",
        )
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(stage_row_from)
        .collect::<StoreResult<Vec<_>>>()?;
        rows.sort_by_key(|r| r.stage);
        Ok(rows)
    }

    pub(super) async fn subtask_releases(
        &self,
        parents: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, TaskStageRow)>> {
        if parents.is_empty() {
            return Ok(Vec::new());
        }
        let listed =
            serde_json::to_string(&parents.iter().map(|i| i.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        sqlx::query(
            "SELECT t.parent_id, s.task_id, s.stage, s.reached_at, s.implied, s.signal_id,
                    s.detail
               FROM task_stages s JOIN tasks t ON t.id = s.task_id
              WHERE t.parent_id IN (SELECT value FROM json_each(?))
                AND s.stage = 'released' AND NOT s.implied
              ORDER BY s.reached_at DESC, s.task_id",
        )
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| Ok((uuid_of(r.try_get("parent_id")?)?, stage_row_from(r)?)))
        .collect()
    }

    pub(super) async fn complete_task(
        &self,
        req: &CompleteRequest,
    ) -> StoreResult<Option<Completed>> {
        let in_scope = self.db.scope();
        let t = &req.transition;
        let mut tx = self.db.write().await?;
        let Some(task) = task_locked(&mut tx, t.task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let stages = project_stages(&mut tx, task.project_id).await?;
        let mut has_pr = pr_of(&mut tx, task.id).await?.is_some();
        let mut linked = None;
        // `links` is only linked in a project with stages; without, completion is as today.
        if !has_pr
            && !stages.is_empty()
            && let Some(link) = &req.link
        {
            has_pr = insert_pr(&mut tx, in_scope, &task, link, req.transition.now).await?;
            linked = has_pr.then_some(link);
        }
        // The task's own stage is its `task_stages` (see `ParentState`); a link made here
        // reaches In PR.
        let mut own = own_stage(&mut tx, task.id).await?;
        if linked.is_some() {
            own = own.max(Some(DeliveryStage::InPr));
        }
        let children = child_states(&mut tx, task.id).await?;
        let target = completion_target(&stages, own, has_pr, &children);
        let (to, stage) = match target {
            CompletionTarget::Done => (TaskStatus::Done, linked.and(own)),
            CompletionTarget::Delivering(s) => (TaskStatus::Delivering, Some(s)),
        };
        // The completion runs through the same guarded change as every transition (block
        // detail cleared, waiting tasks unblocked when it lands on `done`).
        let mut finish = t.clone();
        finish.to = Some(to);
        finish.event = completion_event(&t.event, target);
        let Some(transitioned) = transition_in(&mut tx, in_scope, &finish, stage).await? else {
            // Nothing applies, the link included.
            tx.rollback().await?;
            return Ok(None);
        };
        if let Some(link) = linked {
            insert_stage(&mut tx, in_scope, task.id, DeliveryStage::InPr, t.now).await?;
            let event = pr_linked_event(task.id, &link.url, t.event.actor, t.now);
            insert_event(&mut tx, in_scope, &event, t.token).await?;
        }
        tx.commit().await?;
        Ok(Some(Completed {
            transitioned,
            target,
        }))
    }

    pub(super) async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let moved = advance_locked(&mut tx, in_scope, m).await?;
        if moved.is_some() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(moved)
    }

    pub(super) async fn mark_delivered(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<Transitioned>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = ?1, version = version + 1, updated_at = ?1
              WHERE id = ?2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(ts::enc(now))
        .bind(task.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        let Some(done) = done else {
            tx.rollback().await?;
            return Ok(None);
        };
        let event = marked_done_event(task, actor, now);
        let mut moved = Vec::new();
        let children_complete =
            record_event_into(&mut tx, in_scope, &done, &event, token, &mut moved).await?;
        let mut finished = vec![done.clone()];
        finished.extend(moved.iter().cloned());
        let unblocked =
            unblock_done(&mut tx, in_scope, &finished, now, actor, token, unblock).await?;
        tx.commit().await?;
        Ok(Some(Transitioned {
            task: done,
            children_complete,
            unblocked,
            ancestors: moved,
        }))
    }

    pub(super) async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "INSERT INTO delivery_signals
                 (scope_id, id, project_id, kind, source, version, sha, environment, url,
                  delivery_id,
                  outcome, matched, received_at)
             VALUES (?1, ?2, COALESCE((SELECT merged_into FROM projects WHERE id = ?3), ?3), ?4, ?5,
                     ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT (project_id, delivery_id) WHERE delivery_id IS NOT NULL DO NOTHING",
        )
        .bind(in_scope)
        .bind(s.id.to_string())
        .bind(s.project_id.to_string())
        .bind(s.kind.as_str())
        .bind(s.source.as_str())
        .bind(&s.version)
        .bind(&s.sha)
        .bind(&s.environment)
        .bind(&s.url)
        .bind(&s.delivery_id)
        .bind(s.outcome.as_str())
        .bind(i64::from(s.matched))
        .bind(ts::enc(s.received_at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(if done.rows_affected() == 1 {
            SignalInsert::Inserted
        } else {
            SignalInsert::Duplicate
        })
    }
}
