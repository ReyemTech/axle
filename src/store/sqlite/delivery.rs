//! Delivery: per-project stage settings, PR links, completion and stage moves.

use std::sync::LazyLock;

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::delivery::stages::{CompletionTarget, STAGE_RANK_SQL, completion_target};
use crate::domain::{
    Actor, DeliverySignal, DeliveryStage, ProjectDelivery, ProjectId, Task, TaskEvent, TaskId,
    TaskPr, TaskStageRow, TaskStatus, TokenId,
};
use crate::store::{
    ChildSpecGuard, CompleteRequest, Completed, DeliveringRow, Finished, LinkOutcome,
    LinkPrRequest, LinkedTransition, NewTaskPr, SignalInsert, StageMove, StageMoved, StagesApplied,
    StoreError, StoreResult, TransitionRequest, Transitioned, UnblockRule, completion_event,
    finished_by, late_link, late_link_resumed_event, link_applies, link_refusal,
    linked_at_position, marked_done_event, move_delivers, pr_linked_event, pr_unlinked_event,
    push_moved, stacks, stage_delivered_event, stage_reached_event, stages_delivered_event,
};

use super::SqliteStore;
use super::common::{
    child_states, delivery_from, follow_children, insert_event, live_project, opt_uuid, own_stage,
    parse_text, pr_from, pr_of, project_stages, prs_of, record_event, record_event_into, task_from,
    task_locked, transition_in, ts, unblock_done, upsert_delivery, uuid_of,
};

async fn child_spec_guards(
    conn: &mut SqliteConnection,
    in_scope: &str,
    parent: TaskId,
) -> StoreResult<Vec<ChildSpecGuard>> {
    let rows = sqlx::query(
        "SELECT t.id, t.status, t.version, t.pushed_branch, t.pushed_head, t.pushed_at, t.pushed_session, t.pushed_unpushed,
                (SELECT e.id FROM task_events e
                  WHERE e.scope_id = ?1 AND e.scope_id = t.scope_id AND e.task_id = t.id AND e.kind = 'checked'
                    AND json_extract(e.payload, '$.head') = t.pushed_head
                  ORDER BY e.created_at DESC, e.id DESC LIMIT 1) AS latest_check
           FROM tasks t WHERE t.scope_id = ?1 AND t.parent_id = ?2 ORDER BY t.id"
    )
    .bind(in_scope)
    .bind(parent.to_string())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let push = row
                .try_get::<Option<&str>, _>("pushed_head")?
                .map(|_| super::workspace::push_from(row))
                .transpose()?;
            Ok(ChildSpecGuard {
                child: uuid_of(row.try_get("id")?)?,
                version: row.try_get("version")?,
                status: parse_text(row.try_get("status")?)?,
                push,
                check: opt_uuid(row, "latest_check")?,
            })
        })
        .collect()
}

/// A project's `delivering` tasks, deepest first (most ancestors), then by `(created_at,
/// id)`: children always come before their parents. Binds: scope, project.
const DELIVERING_LEAF_FIRST_SQL: &str = "WITH RECURSIVE chain(id, up, depth) AS (
         SELECT id, parent_id, 0 FROM tasks
          WHERE scope_id = ?1 AND project_id = ?2 AND status = 'delivering'
         UNION ALL
         SELECT c.id, t.parent_id, c.depth + 1 FROM chain c
           JOIN tasks t ON t.scope_id = ?1 AND t.id = c.up)
     SELECT c.id FROM chain c JOIN tasks t ON t.scope_id = ?1 AND t.id = c.id
      GROUP BY c.id, t.created_at
      ORDER BY MAX(c.depth) DESC, t.created_at, c.id";

/// `unlink_pr`'s guarded write; `delivery_stage` clears when the last PR goes. The task's
/// own stage (its `task_stages`) must be before `merged`. Binds: scope, at, id, last.
const UNLINK_SQL: &str = concat!(
    "UPDATE tasks SET delivery_stage = CASE WHEN ?4 THEN NULL ELSE delivery_stage END,
            version = version + 1, updated_at = ?2
      WHERE scope_id = ?1 AND id = ?3 AND status NOT IN ('cancelled', 'delivering')
        AND NOT EXISTS (SELECT 1 FROM task_stages s
                         WHERE s.scope_id = ?1 AND s.task_id = tasks.id
                           AND s.stage IN ('merged', 'released', 'deployed'))
        AND EXISTS (SELECT 1 FROM task_prs p WHERE p.scope_id = ?1 AND p.task_id = tasks.id)
      RETURNING ",
    task_cols!()
);

/// The other task that holds `pr` (by URL, or by repo and number).
async fn pr_owner(
    conn: &mut SqliteConnection,
    in_scope: &str,
    pr: &NewTaskPr,
    except: TaskId,
) -> StoreResult<Option<TaskId>> {
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT task_id FROM task_prs
          WHERE scope_id = ?1 AND task_id <> ?2 AND (url = ?3 OR (repo = ?4 AND number = ?5))
          LIMIT 1",
    )
    .bind(in_scope)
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
    .bind(pr.project_id.unwrap_or(task.project_id).to_string())
    .bind(&pr.repo)
    .bind(pr.number)
    .bind(&pr.url)
    .bind(pr.linked_by.as_str())
    .bind(ts::enc(now))
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() != 1 {
        return Ok(false);
    }
    // The PR's merge, if recorded, may now follow up another or be followed up by task.
    if let Some(n) = pr.number {
        super::delivery_merges::relink_merges(conn, in_scope, &[(pr.repo.clone(), n)]).await?;
    }
    Ok(true)
}

/// Records that the task reached `stage` at `at`, once.
async fn insert_stage(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    stage: DeliveryStage,
    at: OffsetDateTime,
) -> StoreResult<()> {
    let added = sqlx::query(
        "INSERT INTO task_stages (scope_id, task_id, stage, reached_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
    .bind(in_scope)
    .bind(task.to_string())
    .bind(stage.as_str())
    .bind(ts::enc(at))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if added > 0 {
        super::task_spans::stage_reached(conn, in_scope, task, stage.as_str(), at).await?;
        super::task_flow::refresh_task_flow(conn, in_scope, task).await?;
    }
    Ok(())
}

/// Drops the `pr` file reservations of `pr`, a PR unlinked from `task`; its other PRs
/// keep theirs.
async fn drop_pr_reservations(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    pr: &TaskPr,
) -> StoreResult<()> {
    let Some(number) = pr.number else {
        return Ok(());
    };
    sqlx::query(
        "DELETE FROM file_reservations
          WHERE scope_id = ?1 AND task_id = ?2 AND source = 'pr' AND pr_repo = ?3
            AND pr_number = ?4",
    )
    .bind(in_scope)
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
    let Some(task) = task_locked(conn, in_scope, req.task).await? else {
        return Ok(LinkOutcome::NotFound);
    };
    let stack = prs_of(conn, in_scope, task.id).await?;
    let own = own_stage(conn, in_scope, task.id).await?;
    if let Some(refused) = link_refusal(&task, &stack, own, req) {
        return Ok(refused);
    }
    if let Some(owner) = pr_owner(conn, in_scope, &req.pr, task.id).await? {
        return Ok(LinkOutcome::TakenBy(owner));
    }
    if !insert_pr(conn, in_scope, &task, &req.pr, req.now).await? {
        return Err(StoreError::Corrupt(format!("PR {} conflicts", req.pr.url)));
    }
    let after = prs_of(conn, in_scope, task.id).await?;
    let starts_delivery = task.status == TaskStatus::Done
        && req.pr.number.is_some()
        && !project_stages(conn, in_scope, task.project_id)
            .await?
            .is_empty();
    let updated = sqlx::query(concat!(
        "UPDATE tasks SET delivery_stage = COALESCE(delivery_stage, 'in_pr'),
                status = CASE WHEN ?3 THEN 'delivering' ELSE status END,
                done_at = CASE WHEN ?3 THEN NULL ELSE done_at END,
                acked_at = CASE WHEN ?3 THEN NULL ELSE acked_at END,
                version = version + 1, updated_at = ?2
          WHERE scope_id = ?1 AND id = ?4
          RETURNING ",
        task_cols!()
    ))
    .bind(in_scope)
    .bind(ts::enc(req.now))
    .bind(starts_delivery)
    .bind(task.id.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let event = pr_linked_event(task.id, &req.pr.url, req.actor, req.now);
    let updated = record_link(conn, in_scope, task_from(&updated)?, &event, req.token).await?;
    let (position, of) = linked_at_position(&after, &req.pr.url);
    Ok(LinkOutcome::Linked {
        task: updated,
        position,
        of,
    })
}

/// What a link writes after its task row: the In PR stage, `event`, and for a `delivering`
/// task the parent rule over its children. The task as it is after it.
async fn record_link(
    conn: &mut SqliteConnection,
    in_scope: &str,
    mut updated: Task,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<Task> {
    insert_stage(conn, in_scope, updated.id, DeliveryStage::InPr, event.at).await?;
    record_event(conn, in_scope, &updated, event, token).await?;
    if updated.status == TaskStatus::Delivering {
        // A delivering parent now also follows its own PR (forward only).
        let moved = follow_children(
            conn,
            in_scope,
            updated.id,
            updated.project_id,
            updated.delivery_stage,
            event,
        )
        .await?;
        if let Some((p, ev)) = moved {
            record_event(conn, in_scope, &p, &ev, token).await?;
            updated = p;
        }
    }
    Ok(updated)
}

/// The `done` tasks `resume_late_links` moves, with the URL of each one's newest open late
/// link, or of an open link made before it was done if it was done while delivery was off
/// (`done_outside_delivery`), and whether that link is late: one a snapshot taken since `since` still shows open, in a project with a stage
/// after In PR (with In PR alone, the link already reached the last stage). Binds: scope,
/// since, host.
static LATE_DONE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT t.id, p.url, COALESCE(p.linked_at > t.done_at, FALSE) FROM tasks t
       JOIN task_prs p ON p.scope_id = ?1 AND p.task_id = t.id
       JOIN project_delivery d ON d.scope_id = ?1 AND d.project_id = t.project_id
      WHERE t.scope_id = ?1 AND t.status = 'done' AND d.stages NOT IN ('[]', '[\"in_pr\"]')
        AND p.number IS NOT NULL AND p.state = 'open'
        AND (p.linked_at > t.done_at OR {})
        AND EXISTS (SELECT 1 FROM pr_snapshots snap
             WHERE snap.scope_id = ?1 AND snap.forge = 'github' AND snap.host = ?3
               AND snap.repo_path = p.repo
               AND snap.number = p.number AND snap.state = 'open' AND snap.taken_at >= ?2)
      ORDER BY t.id, p.linked_at DESC",
        done_outside_delivery("t")
    )
});

/// Whether task `t`'s newest `done` / `delivered` event is an agent's plain `done` made while
/// delivery was off: not marked done by the human (`delivered`, or a `done` without an agent),
/// not completed into delivery (`delivering`), and not completed with stages on
/// (`delivery_on`). A completion recorded before `delivery_on` existed counts as off: what
/// was recorded then cannot tell an In PR-only project from one without stages.
/// Binds: scope as `?1`.
fn done_outside_delivery(t: &str) -> String {
    format!(
        "COALESCE((SELECT done.kind = 'done' AND done.actor_agent_id IS NOT NULL
                       AND json_extract(done.payload, '$.delivering') IS NULL
                       AND json_extract(done.payload, '$.delivery_on') IS NULL
                 FROM task_events done
                WHERE done.scope_id = ?1 AND done.task_id = {t}.id
                  AND done.kind IN ('done', 'delivered')
                ORDER BY done.created_at DESC, done.id DESC LIMIT 1), 0)"
    )
}

/// `resume_late_links`' move of one task, guarded by the same rule as `LATE_DONE_SQL`, so a
/// task moves once. Binds: scope, now, id, since, host.
static RESUME_LATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks SET status = 'delivering', done_at = NULL, acked_at = NULL,
                delivery_stage = COALESCE(delivery_stage, 'in_pr'),
                version = version + 1, updated_at = ?2
          WHERE scope_id = ?1 AND id = ?3 AND status = 'done'
            AND EXISTS (SELECT 1 FROM project_delivery d
                 WHERE d.scope_id = ?1 AND d.project_id = tasks.project_id
                   AND d.stages NOT IN ('[]', '[\"in_pr\"]'))
            AND EXISTS (SELECT 1 FROM task_prs p
                 WHERE p.scope_id = ?1 AND p.task_id = tasks.id AND p.number IS NOT NULL
                   AND p.state = 'open' AND (p.linked_at > tasks.done_at OR {outside})
                   AND EXISTS (SELECT 1 FROM pr_snapshots snap
                        WHERE snap.scope_id = ?1 AND snap.forge = 'github' AND snap.host = ?5
                          AND snap.repo_path = p.repo AND snap.number = p.number
                          AND snap.state = 'open' AND snap.taken_at >= ?4))
            AND NOT EXISTS (SELECT 1 FROM task_stages s
                 WHERE s.scope_id = ?1 AND s.task_id = tasks.id
                   AND s.stage IN ('merged', 'released', 'deployed'))
          RETURNING {}",
        task_cols!(),
        outside = done_outside_delivery("tasks"),
    )
});

/// `advance_stage`'s forward-only move of a task the parent rule does not drive: writes the
/// stage and, when `deliver` (a delivering leaf at the last stage), finishes the task. A done
/// task (a late link) is not held by its shown stage, which a child in another project can
/// have carried past its own; the caller's own-stage check keeps it forward only, and the
/// shown stage never moves back.
/// Binds: scope, at, id, stage, stage rank, deliver.
static ADVANCE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks
            SET delivery_stage = CASE WHEN {STAGE_RANK_SQL} < ?5 THEN ?4
                                      ELSE delivery_stage END,
                status = CASE WHEN ?6 AND status = 'delivering' THEN 'done' ELSE status END,
                done_at = CASE WHEN ?6 AND status = 'delivering' THEN ?2 ELSE done_at END,
                acked_at = CASE WHEN ?6 AND status = 'delivering' AND {top_acked} THEN ?2
                                ELSE acked_at END,
                version = version + 1, updated_at = ?2
          WHERE scope_id = ?1 AND id = ?3 AND status <> 'cancelled'
            AND (status <> 'done' OR EXISTS (
                 SELECT 1 FROM task_prs p
                  WHERE p.scope_id = ?1 AND p.task_id = tasks.id AND p.number IS NOT NULL
                    AND p.state <> 'closed' AND p.linked_at > tasks.done_at))
            AND (status = 'done' OR {STAGE_RANK_SQL} < ?5)
          RETURNING {}",
        task_cols!(),
        top_acked = top_acked!("?3")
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
    let added = sqlx::query(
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
    .await?
    .rows_affected();
    if added > 0 {
        super::task_spans::stage_reached(conn, in_scope, m.task, stage.as_str(), m.now).await?;
    }
    if added > 0 && !implied {
        super::task_flow::refresh_task_flow(conn, in_scope, m.task).await?;
    }
    Ok(())
}

/// Called after locking the task. Follow the same bounded base-to-head links
/// as the landing check. UNION deduplicates converging paths at each depth.
pub(super) async fn stack_ready(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    total: i64,
) -> StoreResult<bool> {
    let rows = sqlx::query(concat!(
        "WITH RECURSIVE lineage(repo, number, base_ref, depth) AS (
             SELECT repo, number, base_ref, 0 FROM task_prs
              WHERE scope_id = ?1 AND task_id = ?2 AND number IS NOT NULL
             UNION
             SELECT p.repo, p.number, p.base_ref, l.depth + 1
               FROM task_prs p JOIN lineage l ON p.repo = l.repo AND p.head_ref = l.base_ref
              WHERE p.scope_id = ?1 AND p.number IS NOT NULL AND l.depth < ?3)
         SELECT ",
        pr_cols!(),
        ", (SELECT s.snapshot FROM pr_snapshots s
              WHERE s.scope_id = ?1 AND s.forge = 'github' AND s.host = 'github.com'
                AND s.repo_path = p.repo AND s.number = p.number) AS evidence
            FROM task_prs p WHERE p.scope_id = ?1 AND (p.repo, p.number) IN
                (SELECT repo, number FROM lineage)"
    ))
    .bind(in_scope)
    .bind(task.to_string())
    .bind(crate::delivery::landing::MAX_DEPTH as i64)
    .fetch_all(&mut *conn)
    .await?;
    let mut known = Vec::new();
    let mut snapshots = Vec::new();
    for row in rows {
        known.push(pr_from(&row)?);
        if let Some(json) = row.try_get::<Option<&str>, _>("evidence")?
            && let Ok(snapshot) = serde_json::from_str(json)
        {
            snapshots.push(snapshot);
        }
    }
    Ok(crate::store::delivery::expected_prs_landed(
        task, total, &known, &snapshots,
    ))
}

/// `advance_stage` inside its write transaction; the caller commits only `Some`.
async fn advance_locked(
    conn: &mut SqliteConnection,
    in_scope: &str,
    m: &StageMove,
) -> StoreResult<Option<StageMoved>> {
    let Some(task) = task_locked(conn, in_scope, m.task).await? else {
        return Ok(None);
    };
    if m.to >= DeliveryStage::Merged
        && let Some(total) = task.expected_prs
        && !stack_ready(conn, in_scope, task.id, total).await?
    {
        return Ok(None);
    }
    // Forward only, against the task's own stage (see `ParentState`). A done task moves
    // only through a late link (`late_link`), and stays done.
    let closed = match task.status {
        TaskStatus::Cancelled => true,
        TaskStatus::Done => !prs_of(conn, in_scope, task.id)
            .await?
            .iter()
            .any(|p| late_link(&task, p)),
        _ => false,
    };
    if closed || own_stage(conn, in_scope, task.id).await? >= Some(m.to) {
        return Ok(None);
    }
    let has_children = !child_states(conn, in_scope, task.id).await?.is_empty();
    // A delivering parent shows its derived minimum; the parent rule moves it below.
    let parent_rule = task.status == TaskStatus::Delivering && has_children;
    let updated = if parent_rule {
        sqlx::query(concat!(
            "UPDATE tasks SET version = version + 1, updated_at = ?2
              WHERE scope_id = ?1 AND id = ?3 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(ts::enc(m.now))
        .bind(task.id.to_string())
        .fetch_optional(&mut *conn)
        .await?
    } else {
        let stages = project_stages(conn, in_scope, task.project_id).await?;
        sqlx::query(ADVANCE_SQL.as_str())
            .bind(in_scope)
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
    // A done task moved by a late link stays done: no `delivered` event.
    let delivered = task.status != TaskStatus::Done && updated.status == TaskStatus::Done;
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
            in_scope,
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
        delivered: task.status != TaskStatus::Done && updated.status == TaskStatus::Done,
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
        .bind(in_scope)
        .bind(d.project_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
    let (mut moved, mut finished) = (Vec::new(), Vec::new());
    for id in &delivering {
        let id: TaskId = uuid_of(id)?;
        let state = DeliveringRow {
            task: id,
            stage: own_stage(conn, in_scope, id).await?,
            has_pr: pr_of(conn, in_scope, id).await?.is_some(),
            children: child_states(conn, in_scope, id).await?,
        };
        if !finished_by(&d.stages, &state) {
            continue;
        }
        let done = sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = ?2, version = version + 1, updated_at = ?2,
                    acked_at = CASE WHEN ",
            top_acked!("?3"),
            " THEN ?2 ELSE acked_at END
              WHERE scope_id = ?1 AND id = ?3 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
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
    for task in &moved {
        super::tasks::enqueue_source_lifecycle_in(conn, in_scope, task, d.updated_at).await?;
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
    async fn enqueue_pr_closes_effects(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        req: &LinkPrRequest,
    ) -> StoreResult<()> {
        let Some(number) = req.pr.number else {
            return Ok(());
        };
        let refs = sqlx::query("SELECT host,external_id,canonical_url,metadata_json FROM external_refs WHERE scope_id = ?1 AND task_id=?2 AND source='github'")
            .bind(self.db.scope()).bind(req.task.to_string()).fetch_all(&mut **tx).await?;
        for r in refs {
            let host: String = r.try_get("host")?;
            let external_id: String = r.try_get("external_id")?;
            let url: String = r.try_get("canonical_url")?;
            let metadata: String = r.try_get("metadata_json")?;
            let repo = serde_json::from_str::<serde_json::Value>(&metadata)
                .ok()
                .and_then(|v| v["repository"].as_str().map(str::to_string))
                .unwrap_or_default();
            let issue = serde_json::from_str::<serde_json::Value>(&metadata)
                .ok()
                .and_then(|v| v["number"].as_i64())
                .unwrap_or_default();
            if repo.is_empty() || issue <= 0 {
                continue;
            }
            let payload = serde_json::json!({"repository":repo,"issue_number":issue,"issue_url":url,"pr_repository":req.pr.repo,"pr_number":number}).to_string();
            let (id, effect_key, at) = (
                uuid::Uuid::new_v4().to_string(),
                format!(
                    "task:{}:pr:{}:{}:related:{}",
                    req.task, req.pr.repo, number, issue
                ),
                ts::enc(req.now),
            );
            let n = sqlx::query("INSERT OR IGNORE INTO task_source_effects (scope_id,id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES (?1,?2,'github',?3,?4,?5,'update_pr_related',?6,?7,?7)")
                .bind(self.db.scope()).bind(&id).bind(host).bind(external_id)
                .bind(&effect_key).bind(payload).bind(&at)
                .execute(&mut **tx).await?.rows_affected();
            if n == 1 {
                super::task_sources::enqueue_task_source_queue(
                    tx,
                    self.db.scope(),
                    &id,
                    "update_pr_related",
                    &effect_key,
                    &at,
                    &at,
                )
                .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn get_project_delivery(
        &self,
        project: ProjectId,
    ) -> StoreResult<Option<ProjectDelivery>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery
             WHERE scope_id = ?1 AND project_id = COALESCE((SELECT merged_into FROM projects
               WHERE scope_id = ?1 AND id = ?2), ?2)"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(delivery_from)
        .transpose()
    }

    pub(super) async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE scope_id = ?1 ORDER BY project_id"
        ))
        .bind(in_scope)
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
            project_id: live_project(&mut tx, in_scope, d.project_id).await?,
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
        let project = live_project(&mut tx, in_scope, project).await?;
        let Some(mut delivery) = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE scope_id = ?1 AND project_id = ?2"
        ))
        .bind(in_scope)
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

    pub(super) async fn sync_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        force: bool,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<StagesApplied>> {
        let in_scope = self.db.scope();
        // One writer at a time: the settings, files and row read here stay as read.
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, project).await?;
        let key: String =
            sqlx::query_scalar("SELECT key FROM projects WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(project.to_string())
                .fetch_one(&mut *tx)
                .await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE scope_id = ?1 AND project_id = ?2"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(delivery_from)
        .transpose()?;
        let effective = Self::project_effective(&mut tx, in_scope, &project.to_string()).await?;
        let Some(d) = crate::store::synced_delivery(&effective, project, &key, row, now, force)
        else {
            tx.rollback().await?;
            return Ok(None);
        };
        upsert_delivery(&mut tx, in_scope, &d).await?;
        let applied = apply_project_delivery(&mut tx, in_scope, &d, None, unblock).await?;
        tx.commit().await?;
        Ok(Some(applied))
    }

    pub(super) async fn resume_late_links(
        &self,
        host: &str,
        now: OffsetDateTime,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Task>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let rows: Vec<(String, String, bool)> = sqlx::query_as(LATE_DONE_SQL.as_str())
            .bind(in_scope)
            .bind(ts::enc(since))
            .bind(host)
            .fetch_all(&mut *tx)
            .await?;
        let mut moved = Vec::new();
        let mut last: Option<&str> = None;
        for (id, url, late) in &rows {
            // Rows come newest link first per task: the first names the PR.
            if last == Some(id.as_str()) {
                continue;
            }
            last = Some(id);
            let Some(row) = sqlx::query(RESUME_LATE_SQL.as_str())
                .bind(in_scope)
                .bind(ts::enc(now))
                .bind(id)
                .bind(ts::enc(since))
                .bind(host)
                .fetch_optional(&mut *tx)
                .await?
            else {
                continue;
            };
            let task = task_from(&row)?;
            let event = late_link_resumed_event(task.id, url, *late, now);
            moved.push(record_link(&mut tx, in_scope, task, &event, None).await?);
        }
        tx.commit().await?;
        Ok(moved)
    }

    pub(super) async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let outcome = link_locked(&mut tx, in_scope, req).await?;
        if matches!(outcome, LinkOutcome::Linked { .. }) {
            self.enqueue_pr_closes_effects(&mut tx, req).await?;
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
        self.enqueue_pr_closes_effects(&mut tx, link).await?;
        let Some(transitioned) = transition_in(&mut tx, in_scope, req, None).await? else {
            // The link is rolled back with the transition that did not apply.
            tx.rollback().await?;
            return Ok(LinkedTransition::Missed);
        };
        super::tasks::enqueue_source_lifecycle_in(&mut tx, in_scope, &transitioned.task, req.now)
            .await?;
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
        let stack = prs_of(&mut tx, in_scope, task).await?;
        let Some(previous) = stack.iter().find(|p| p.url == url).cloned() else {
            tx.rollback().await?;
            return Ok(None);
        };
        let updated = sqlx::query(UNLINK_SQL)
            .bind(in_scope)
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
        sqlx::query("DELETE FROM task_prs WHERE scope_id = ?1 AND task_id = ?2 AND url = ?3")
            .bind(in_scope)
            .bind(task.to_string())
            .bind(url)
            .execute(&mut *tx)
            .await?;
        drop_pr_reservations(&mut tx, in_scope, task, &previous).await?;
        if let Some(n) = previous.number {
            // Its merge no longer has this task's relations.
            super::delivery_merges::relink_merges(&mut tx, in_scope, &[(previous.repo.clone(), n)])
                .await?;
        }
        let event = pr_unlinked_event(task, &previous, actor, now);
        record_event(&mut tx, in_scope, &updated, &event, token).await?;
        tx.commit().await?;
        Ok(Some(previous))
    }

    pub(super) async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        let in_scope = self.db.scope();
        let mut conn = self.db.read().await?;
        pr_of(&mut conn, in_scope, task).await
    }

    pub(super) async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        let in_scope = self.db.scope();
        let listed =
            serde_json::to_string(&tasks.iter().map(|i| i.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        let rows = sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            // Driven from the listed ids (`CROSS JOIN` keeps that order) through
            // `task_prs_task`: with `task_id IN (…)` the planner took the scope's whole
            // `task_prs_url` range, every PR ever linked.
            " FROM (SELECT DISTINCT value AS listed_id FROM json_each(?2)) j
              CROSS JOIN task_prs
             WHERE task_prs.scope_id = ?1 AND task_prs.task_id = j.listed_id
             ORDER BY task_id"
        ))
        .bind(in_scope)
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(pr_from)
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(stacks(rows))
    }

    pub(super) async fn task_stages_of(&self, ids: &[TaskId]) -> StoreResult<Vec<TaskStageRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        let mut rows = sqlx::query(
            "SELECT task_id, stage, reached_at, implied, signal_id, detail
               FROM task_stages
              WHERE scope_id = ?1 AND task_id IN (SELECT value FROM json_each(?2))",
        )
        .bind(self.db.scope())
        .bind(serde_json::to_string(&ids).expect("strings serialize"))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(stage_row_from)
        .collect::<StoreResult<Vec<_>>>()?;
        rows.sort_by_key(|r| (r.task_id, r.stage));
        Ok(rows)
    }

    pub(super) async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        let in_scope = self.db.scope();
        let mut rows = sqlx::query(
            "SELECT task_id, stage, reached_at, implied, signal_id, detail
               FROM task_stages WHERE scope_id = ?1 AND task_id = ?2",
        )
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        if parents.is_empty() {
            return Ok(Vec::new());
        }
        let listed =
            serde_json::to_string(&parents.iter().map(|i| i.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        sqlx::query(
            "SELECT t.parent_id, s.task_id, s.stage, s.reached_at, s.implied, s.signal_id,
                    s.detail
               FROM task_stages s JOIN tasks t ON t.scope_id = ?1 AND t.id = s.task_id
              WHERE s.scope_id = ?1 AND t.parent_id IN (SELECT value FROM json_each(?2))
                AND s.stage = 'released' AND NOT s.implied
              ORDER BY s.reached_at DESC, s.task_id",
        )
        .bind(in_scope)
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| Ok((uuid_of(r.try_get("parent_id")?)?, stage_row_from(r)?)))
        .collect()
    }

    pub(super) async fn released_stranded(&self) -> StoreResult<Vec<(Task, bool)>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            ", EXISTS (SELECT 1 FROM task_prs p
                        WHERE p.scope_id = ?1 AND p.task_id = tasks.id) AS has_pr
             FROM tasks
             WHERE scope_id = ?1 AND status IN ('open', 'claimed', 'blocked', 'review')
               AND EXISTS (SELECT 1 FROM project_delivery d
                            WHERE d.scope_id = ?1 AND d.project_id = tasks.project_id
                              AND d.stages <> '[]')
               AND (EXISTS (SELECT 1 FROM task_stages s
                             WHERE s.scope_id = ?1 AND s.task_id = tasks.id
                               AND s.stage IN ('in_pr', 'merged', 'released', 'deployed'))
                    OR (NOT EXISTS (SELECT 1 FROM task_prs p
                                     WHERE p.scope_id = ?1 AND p.task_id = tasks.id)
                        AND EXISTS (SELECT 1 FROM tasks c
                                     WHERE c.scope_id = ?1 AND c.parent_id = tasks.id)))
               AND NOT EXISTS (SELECT 1 FROM task_prs p
                                WHERE p.scope_id = ?1 AND p.task_id = tasks.id
                                  AND p.state = 'open')
               AND NOT EXISTS (SELECT 1 FROM tasks c
                                WHERE c.scope_id = ?1 AND c.parent_id = tasks.id
                                  AND c.status NOT IN ('done', 'cancelled'))
             ORDER BY created_at, id"
        ))
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| Ok((task_from(r)?, r.try_get::<bool, _>("has_pr")?)))
        .collect()
    }

    pub(super) async fn complete_task(
        &self,
        req: &CompleteRequest,
    ) -> StoreResult<Option<Completed>> {
        let in_scope = self.db.scope();
        let t = &req.transition;
        let mut tx = self.db.write().await?;
        let Some(task) = task_locked(&mut tx, in_scope, t.task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if let Some(total) = task.expected_prs {
            // Explicit task_complete closes the declaration in the same transaction.
            // System completion (including the released sweep) must earn it.
            if matches!(t.event.actor, Actor::Agent(..)) && !req.released_only {
                sqlx::query("UPDATE tasks SET expected_prs = NULL WHERE scope_id = ?1 AND id = ?2")
                    .bind(in_scope)
                    .bind(task.id.to_string())
                    .execute(&mut *tx)
                    .await?;
            } else if !stack_ready(&mut tx, in_scope, task.id, total).await? {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        if let Some(expected) = &req.child_specs
            && child_spec_guards(&mut tx, in_scope, task.id).await? != *expected
        {
            tx.rollback().await?;
            return Ok(None);
        }
        if let Some(expected) = &req.push_head {
            let head: Option<String> =
                sqlx::query_scalar("SELECT pushed_head FROM tasks WHERE scope_id = ?1 AND id = ?2")
                    .bind(in_scope)
                    .bind(task.id.to_string())
                    .fetch_one(&mut *tx)
                    .await?;
            if head != *expected {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let stages = project_stages(&mut tx, in_scope, task.project_id).await?;
        let mut has_pr = pr_of(&mut tx, in_scope, task.id).await?.is_some();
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
        let mut own = own_stage(&mut tx, in_scope, task.id).await?;
        if linked.is_some() {
            own = own.max(Some(DeliveryStage::InPr));
        }
        let children = child_states(&mut tx, in_scope, task.id).await?;
        if req.released_only {
            let open: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM task_prs
                                 WHERE scope_id = ?1 AND task_id = ?2 AND state = 'open')",
            )
            .bind(in_scope)
            .bind(task.id.to_string())
            .fetch_one(&mut *tx)
            .await?;
            if !crate::store::released_complete(
                &stages,
                own,
                has_pr,
                open,
                &children,
                task.requires_plan,
                task.plan_state,
            ) {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        let target = completion_target(&stages, own, has_pr, &children);
        let (to, stage) = match target {
            CompletionTarget::Done => (TaskStatus::Done, linked.and(own)),
            CompletionTarget::Delivering(s) => (TaskStatus::Delivering, Some(s)),
        };
        // The completion runs through the same guarded change as every transition (block
        // detail cleared, waiting tasks unblocked when it lands on `done`).
        let mut finish = t.clone();
        finish.to = Some(to);
        finish.event = completion_event(&t.event, target, &stages);
        let Some(transitioned) = transition_in(&mut tx, in_scope, &finish, stage).await? else {
            // Nothing applies, the link included.
            tx.rollback().await?;
            return Ok(None);
        };
        super::tasks::enqueue_source_lifecycle_in(&mut tx, in_scope, &transitioned.task, t.now)
            .await?;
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
        if let Some(moved) = &moved {
            for task in std::iter::once(&moved.task).chain(&moved.ancestors) {
                super::tasks::enqueue_source_lifecycle_in(&mut tx, in_scope, task, m.now).await?;
            }
        }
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
                SET status = 'done', done_at = ?2, version = version + 1, updated_at = ?2,
                    acked_at = CASE WHEN ",
            top_acked!("?3"),
            " THEN ?2 ELSE acked_at END
              WHERE scope_id = ?1 AND id = ?3 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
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
        let transitioned = Transitioned {
            task: done,
            children_complete,
            unblocked,
            ancestors: moved,
        };
        super::tasks::enqueue_source_lifecycle_in(&mut tx, in_scope, &transitioned.task, now)
            .await?;
        tx.commit().await?;
        Ok(Some(transitioned))
    }

    pub(super) async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "INSERT INTO delivery_signals
                 (scope_id, id, project_id, kind, source, version, sha, environment, url,
                  delivery_id,
                  outcome, matched, received_at)
             VALUES (?2, ?3, COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1
               AND id = ?4), ?4), ?5, ?6,
                     ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT DO NOTHING",
        )
        .bind(in_scope)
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
