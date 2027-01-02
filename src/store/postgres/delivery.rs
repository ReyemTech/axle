//! Delivery: per-project stage settings, PR links, completion and stage moves.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use std::sync::LazyLock;

use crate::delivery::stages::{CompletionTarget, STAGE_RANK_SQL, completion_target};
use crate::domain::{
    Actor, DeliverySignal, DeliveryStage, MessageId, ProjectDelivery, ProjectId, Task, TaskEvent,
    TaskId, TaskPr, TaskStageRow, TaskStatus, TokenId,
};
use crate::store::{
    ChildSpecGuard, CompleteRequest, Completed, DeliveringRow, Finished, LinkOutcome,
    LinkPrRequest, LinkedTransition, NewTaskPr, SignalInsert, StageMove, StageMoved, StagesApplied,
    StoreError, StoreResult, TransitionRequest, Transitioned, UnblockRule, completion_event,
    finished_by, late_link, late_link_resumed_event, link_applies, link_refusal,
    linked_at_position, marked_done_event, move_delivers, pr_linked_event, pr_unlinked_event,
    push_moved, stacks, stage_delivered_event, stage_reached_event, stages_delivered_event,
};

use super::PostgresStore;
use super::common::{
    begin, child_states, delivery_from, follow_children, insert_event, live_project, own_stage,
    parse_text, pr_from, pr_of, project_stages, prs_of, record_event, record_event_into, task_from,
    task_lock, task_locked, transition_in, unblock_done, upsert_delivery,
};

async fn child_spec_guards(
    conn: &mut PgConnection,
    parent: TaskId,
) -> StoreResult<Vec<ChildSpecGuard>> {
    // The parent's FOR UPDATE lock covers new child references. Lock existing children
    // before the evidence read so pushes, status updates and new checked-event foreign
    // keys queue behind us. A separate read sees a check that committed while we waited.
    sqlx::query("SELECT id FROM tasks WHERE scope_id = axl_current_scope() AND parent_id = $1 ORDER BY id FOR UPDATE")
        .bind(parent.as_uuid())
        .fetch_all(&mut *conn)
        .await?;
    let rows = sqlx::query(
        "SELECT t.id, t.status, t.version, t.pushed_branch, t.pushed_head, t.pushed_at, t.pushed_session, t.pushed_unpushed,
                (SELECT e.id FROM task_events e
                  WHERE e.scope_id = t.scope_id AND e.task_id = t.id AND e.kind = 'checked'
                    AND e.payload->>'head' = t.pushed_head
                  ORDER BY e.created_at DESC, e.id DESC LIMIT 1) AS latest_check
           FROM tasks t WHERE t.scope_id = axl_current_scope() AND t.parent_id = $1 ORDER BY t.id"
    )
    .bind(parent.as_uuid())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let push = row
                .try_get::<Option<&str>, _>("pushed_head")?
                .map(|_| super::workspace::push_from(row))
                .transpose()?;
            Ok(ChildSpecGuard {
                child: row.try_get::<Uuid, _>("id")?.into(),
                version: row.try_get("version")?,
                status: parse_text(row.try_get("status")?)?,
                push,
                check: row.try_get("latest_check")?,
            })
        })
        .collect()
}

/// `unlink_pr`'s guarded write; `delivery_stage` clears when the last PR goes. The task's
/// own stage (its `task_stages`, read after the row lock) must be before `merged`. Binds:
/// at, id, last.
const UNLINK_SQL: &str = concat!(
    "UPDATE tasks SET delivery_stage = CASE WHEN $3::boolean THEN NULL ELSE delivery_stage END,
            version = version + 1, updated_at = $1
      WHERE id = $2 AND status NOT IN ('cancelled', 'delivering')
        AND NOT EXISTS (SELECT 1 FROM task_stages s
                         WHERE s.task_id = tasks.id
                           AND s.stage IN ('merged', 'released', 'deployed'))
        AND EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id)
      RETURNING ",
    task_cols!()
);

/// A project's `delivering` tasks, deepest first (most ancestors), then by `(created_at,
/// id)`: children always come before their parents, the order every child change locks in
/// (child, then parent). Binds: project.
const DELIVERING_LEAF_FIRST_SQL: &str = "WITH RECURSIVE chain(id, up, depth) AS (
         SELECT id, parent_id, 0 FROM tasks WHERE project_id = $1 AND status = 'delivering'
         UNION ALL
         SELECT c.id, t.parent_id, c.depth + 1 FROM chain c JOIN tasks t ON t.id = c.up)
     SELECT c.id FROM chain c JOIN tasks t ON t.id = c.id
      GROUP BY c.id, t.created_at
      ORDER BY MAX(c.depth) DESC, t.created_at, c.id";

/// The other task that holds `pr` (by URL, or by repo and number).
async fn pr_owner(
    conn: &mut PgConnection,
    pr: &NewTaskPr,
    except: TaskId,
) -> StoreResult<Option<TaskId>> {
    let owner: Option<Uuid> = sqlx::query_scalar(
        "SELECT task_id FROM task_prs
          WHERE task_id <> $1 AND (url = $2 OR (repo = $3 AND number = $4::bigint))
          LIMIT 1",
    )
    .bind(except.as_uuid())
    .bind(&pr.url)
    .bind(&pr.repo)
    .bind(pr.number)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(owner.map(Into::into))
}

/// Inserts the task's PR row unless the PR (or a row for the task) already exists; whether
/// it was inserted. A conflicting row still being written by another transaction is waited
/// for, so a race for one PR has one winner.
async fn insert_pr(
    conn: &mut PgConnection,
    task: &Task,
    pr: &NewTaskPr,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, linked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT DO NOTHING",
    )
    .bind(task.id.as_uuid())
    .bind(pr.project_id.unwrap_or(task.project_id).as_uuid())
    .bind(&pr.repo)
    .bind(pr.number)
    .bind(&pr.url)
    .bind(pr.linked_by.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() != 1 {
        return Ok(false);
    }
    // The PR's merge, if recorded, may now follow up another or be followed up by task.
    if let Some(n) = pr.number {
        super::delivery_merges::relink_merges(conn, &[(pr.repo.clone(), n)]).await?;
    }
    Ok(true)
}

/// Records that the task reached `stage` at `at`, once.
async fn insert_stage(
    conn: &mut PgConnection,
    task: TaskId,
    stage: DeliveryStage,
    at: OffsetDateTime,
) -> StoreResult<()> {
    let added = sqlx::query(
        "INSERT INTO task_stages (task_id, stage, reached_at) VALUES ($1, $2, $3)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
    .bind(task.as_uuid())
    .bind(stage.as_str())
    .bind(at)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if added > 0 {
        super::task_spans::stage_reached(conn, task, stage.as_str(), at).await?;
        super::task_flow::refresh_task_flow(conn, task).await?;
    }
    Ok(())
}

/// Drops the `pr` file reservations of `pr`, a PR unlinked from `task`; its other PRs
/// keep theirs.
async fn drop_pr_reservations(
    conn: &mut PgConnection,
    task: TaskId,
    pr: &TaskPr,
) -> StoreResult<()> {
    let Some(number) = pr.number else {
        return Ok(());
    };
    sqlx::query(
        "DELETE FROM file_reservations
          WHERE task_id = $1 AND source = 'pr' AND pr_repo = $2 AND pr_number = $3",
    )
    .bind(task.as_uuid())
    .bind(&pr.repo)
    .bind(number)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `link_pr` inside its transaction, holding `TASK_LOCK`, after locking the task; the caller
/// commits only `Linked`.
async fn link_locked(conn: &mut PgConnection, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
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
    if !insert_pr(conn, &task, &req.pr, req.now).await? {
        // Another task linked it since the check above (and has committed).
        return match pr_owner(conn, &req.pr, task.id).await? {
            Some(owner) => Ok(LinkOutcome::TakenBy(owner)),
            None => Err(StoreError::Corrupt(format!("PR {} conflicts", req.pr.url))),
        };
    }
    let after = prs_of(conn, task.id).await?;
    let starts_delivery = task.status == TaskStatus::Done
        && req.pr.number.is_some()
        && !project_stages(conn, task.project_id).await?.is_empty();
    let updated = sqlx::query(concat!(
        "UPDATE tasks SET delivery_stage = COALESCE(delivery_stage, 'in_pr'),
                status = CASE WHEN $1 THEN 'delivering' ELSE status END,
                done_at = CASE WHEN $1 THEN NULL ELSE done_at END,
                acked_at = CASE WHEN $1 THEN NULL ELSE acked_at END,
                version = version + 1, updated_at = $2
          WHERE id = $3
          RETURNING ",
        task_cols!()
    ))
    .bind(starts_delivery)
    .bind(req.now)
    .bind(task.id.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    let event = pr_linked_event(task.id, &req.pr.url, req.actor, req.now);
    let updated = record_link(conn, task_from(&updated)?, &event, req.token).await?;
    let (position, of) = linked_at_position(&after, &req.pr.url);
    Ok(LinkOutcome::Linked {
        task: updated,
        position,
        of,
    })
}

/// What a link writes after its task row (locked): the In PR stage, `event`, and for a
/// `delivering` task the parent rule over its children. The task as it is after it.
async fn record_link(
    conn: &mut PgConnection,
    mut updated: Task,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<Task> {
    insert_stage(conn, updated.id, DeliveryStage::InPr, event.at).await?;
    record_event(conn, &updated, event, token).await?;
    if updated.status == TaskStatus::Delivering {
        // A delivering parent now also follows its own PR (forward only); its row is locked.
        let moved = follow_children(
            conn,
            updated.id,
            updated.project_id,
            updated.delivery_stage,
            event,
        )
        .await?;
        if let Some((p, ev)) = moved {
            record_event(conn, &p, &ev, token).await?;
            updated = p;
        }
    }
    Ok(updated)
}

/// The `done` tasks `resume_late_links` moves, with the URL of each one's newest open late
/// link, or of an open link made before it was done if it was done while delivery was off
/// (`done_outside_delivery`), and whether that link is late: one a snapshot taken since `since` still shows open, in a project with a stage
/// after In PR (with In PR alone, the link already reached the last stage). Binds: since,
/// host.
static LATE_DONE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT t.id, p.url, COALESCE(p.linked_at > t.done_at, FALSE) FROM tasks t
       JOIN task_prs p ON p.task_id = t.id
       JOIN project_delivery d ON d.project_id = t.project_id
      WHERE t.status = 'done' AND d.stages NOT IN ('[]'::jsonb, '[\"in_pr\"]'::jsonb)
        AND p.number IS NOT NULL AND p.state = 'open'
        AND (p.linked_at > t.done_at OR {})
        AND EXISTS (SELECT 1 FROM pr_snapshots snap
             WHERE snap.forge = 'github' AND snap.host = $2 AND snap.repo_path = p.repo
               AND snap.number = p.number AND snap.state = 'open' AND snap.taken_at >= $1)
      ORDER BY t.id, p.linked_at DESC",
        done_outside_delivery("t")
    )
});

/// Whether task `t`'s newest `done` / `delivered` event is an agent's plain `done` made while
/// delivery was off: not marked done by the human (`delivered`, or a `done` without an agent),
/// not completed into delivery (`delivering`), and not completed with stages on
/// (`delivery_on`). A completion recorded before `delivery_on` existed counts as off: what
/// was recorded then cannot tell an In PR-only project from one without stages.
fn done_outside_delivery(t: &str) -> String {
    format!(
        "COALESCE((SELECT done.kind = 'done' AND done.actor_agent_id IS NOT NULL
                       AND NOT COALESCE(done.payload ? 'delivering', false)
                       AND NOT COALESCE(done.payload ? 'delivery_on', false)
                 FROM task_events done
                WHERE done.task_id = {t}.id AND done.kind IN ('done', 'delivered')
                ORDER BY done.created_at DESC, done.id DESC LIMIT 1), false)"
    )
}

/// `resume_late_links`' move of one task, guarded by the same rule as `LATE_DONE_SQL`, so a
/// task moves once (a concurrent mover re-reads `status` and misses). Binds: now, id, since,
/// host.
static RESUME_LATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks SET status = 'delivering', done_at = NULL, acked_at = NULL,
                delivery_stage = COALESCE(delivery_stage, 'in_pr'),
                version = version + 1, updated_at = $1
          WHERE id = $2 AND status = 'done'
            AND EXISTS (SELECT 1 FROM project_delivery d
                 WHERE d.project_id = tasks.project_id
                   AND d.stages NOT IN ('[]'::jsonb, '[\"in_pr\"]'::jsonb))
            AND EXISTS (SELECT 1 FROM task_prs p
                 WHERE p.task_id = tasks.id AND p.number IS NOT NULL
                   AND p.state = 'open' AND (p.linked_at > tasks.done_at OR {outside})
                   AND EXISTS (SELECT 1 FROM pr_snapshots snap
                        WHERE snap.forge = 'github' AND snap.host = $4 AND snap.repo_path = p.repo
                          AND snap.number = p.number AND snap.state = 'open'
                          AND snap.taken_at >= $3))
            AND NOT EXISTS (SELECT 1 FROM task_stages s
                 WHERE s.task_id = tasks.id AND s.stage IN ('merged', 'released', 'deployed'))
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
/// Binds: at, id, stage, stage rank, deliver.
static ADVANCE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks
            SET delivery_stage = CASE WHEN {STAGE_RANK_SQL} < $4::int4 THEN $3
                                      ELSE delivery_stage END,
                status = CASE WHEN $5::boolean AND status = 'delivering' THEN 'done'
                              ELSE status END,
                done_at = CASE WHEN $5::boolean AND status = 'delivering' THEN $1
                               ELSE done_at END,
                acked_at = CASE WHEN $5::boolean AND status = 'delivering' AND {top_acked}
                                THEN $1 ELSE acked_at END,
                version = version + 1, updated_at = $1
          WHERE id = $2 AND status <> 'cancelled'
            AND (status <> 'done' OR EXISTS (
                 SELECT 1 FROM task_prs p
                  WHERE p.task_id = tasks.id AND p.number IS NOT NULL
                    AND p.state <> 'closed' AND p.linked_at > tasks.done_at))
            AND (status = 'done' OR {STAGE_RANK_SQL} < $4::int4)
          RETURNING {}",
        task_cols!(),
        top_acked = top_acked!("$2")
    )
});

/// Records a stage of `m` on its task, once: `m.to` with the signal and detail, or an implied
/// stage (signal only).
async fn insert_moved_stage(
    conn: &mut PgConnection,
    m: &StageMove,
    stage: DeliveryStage,
) -> StoreResult<()> {
    let implied = stage != m.to;
    let added = sqlx::query(
        "INSERT INTO task_stages (task_id, stage, reached_at, implied, signal_id, detail)
         VALUES ($1, $2, $3, $4, $5, $6::jsonb)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
    .bind(m.task.as_uuid())
    .bind(stage.as_str())
    .bind(m.now)
    .bind(implied)
    .bind(m.signal_id)
    .bind(if implied {
        None
    } else {
        m.detail.as_ref().map(|d| d.to_string())
    })
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if added > 0 {
        super::task_spans::stage_reached(conn, m.task, stage.as_str(), m.now).await?;
    }
    if added > 0 && !implied {
        super::task_flow::refresh_task_flow(conn, m.task).await?;
    }
    Ok(())
}

/// Called after locking the task. Follow the same bounded base-to-head links
/// as the landing check. UNION deduplicates converging paths at each depth.
pub(super) async fn stack_ready(
    conn: &mut PgConnection,
    task: TaskId,
    total: i64,
) -> StoreResult<bool> {
    let rows = sqlx::query(concat!(
        "WITH RECURSIVE lineage(repo, number, base_ref, depth) AS (
             SELECT repo, number, base_ref, 0 FROM task_prs
              WHERE task_id = $1 AND number IS NOT NULL
             UNION
             SELECT p.repo, p.number, p.base_ref, l.depth + 1
               FROM task_prs p JOIN lineage l ON p.repo = l.repo AND p.head_ref = l.base_ref
              WHERE p.number IS NOT NULL AND l.depth < $2)
         SELECT ",
        pr_cols!(),
        ", (SELECT s.snapshot::text FROM pr_snapshots s
              WHERE s.forge = 'github' AND s.host = 'github.com'
                AND s.repo_path = p.repo AND s.number = p.number) AS evidence
            FROM task_prs p WHERE (p.repo, p.number) IN
                (SELECT repo, number FROM lineage)"
    ))
    .bind(task.as_uuid())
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

/// `advance_stage` inside its transaction; the caller commits only `Some`. The task row is
/// locked first (a racing move waits here and then misses the guard), before the parent rule
/// locks its parent.
async fn advance_locked(conn: &mut PgConnection, m: &StageMove) -> StoreResult<Option<StageMoved>> {
    let Some(task) = task_locked(conn, m.task).await? else {
        return Ok(None);
    };
    if m.to >= DeliveryStage::Merged
        && let Some(total) = task.expected_prs
        && !stack_ready(conn, task.id, total).await?
    {
        return Ok(None);
    }
    // Forward only, against the task's own stage (see `ParentState`), read after the lock.
    // A done task moves only through a late link (`late_link`), and stays done.
    let closed = match task.status {
        TaskStatus::Cancelled => true,
        TaskStatus::Done => !prs_of(conn, task.id)
            .await?
            .iter()
            .any(|p| late_link(&task, p)),
        _ => false,
    };
    if closed || own_stage(conn, task.id).await? >= Some(m.to) {
        return Ok(None);
    }
    let has_children = !child_states(conn, task.id).await?.is_empty();
    // A delivering parent shows its derived minimum; the parent rule moves it below.
    let parent_rule = task.status == TaskStatus::Delivering && has_children;
    let updated = if parent_rule {
        sqlx::query(concat!(
            "UPDATE tasks SET version = version + 1, updated_at = $1
              WHERE id = $2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(m.now)
        .bind(task.id.as_uuid())
        .fetch_optional(&mut *conn)
        .await?
    } else {
        let stages = project_stages(conn, task.project_id).await?;
        sqlx::query(ADVANCE_SQL.as_str())
            .bind(m.now)
            .bind(task.id.as_uuid())
            .bind(m.to.as_str())
            .bind(i32::from(m.to.rank()))
            .bind(move_delivers(&stages, task.status, has_children, m.to))
            .fetch_optional(&mut *conn)
            .await?
    };
    let Some(mut updated) = updated.as_ref().map(task_from).transpose()? else {
        return Ok(None);
    };
    for &stage in &m.implied {
        insert_moved_stage(conn, m, stage).await?;
    }
    insert_moved_stage(conn, m, m.to).await?;
    let reached = stage_reached_event(m);
    // A done task moved by a late link stays done: no `delivered` event.
    let delivered = task.status != TaskStatus::Done && updated.status == TaskStatus::Done;
    let mut moved = Vec::new();
    let mut children_complete = if delivered {
        insert_event(conn, &reached, m.token).await?;
        record_event_into(
            conn,
            &updated,
            &stage_delivered_event(m),
            m.token,
            &mut moved,
        )
        .await?
    } else {
        record_event_into(conn, &updated, &reached, m.token, &mut moved).await?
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
            let closed = record_event_into(conn, &p, &ev, m.token, &mut moved).await?;
            children_complete.extend(closed);
            updated = p;
        }
    }
    let ancestors: Vec<Task> = moved.into_iter().filter(|t| t.id != updated.id).collect();
    let mut finished = vec![updated.clone()];
    finished.extend(ancestors.iter().cloned());
    let unblocked = unblock_done(conn, &finished, m.now, m.actor, m.token, m.unblock).await?;
    Ok(Some(StageMoved {
        delivered: task.status != TaskStatus::Done && updated.status == TaskStatus::Done,
        children_complete,
        task: updated,
        unblocked,
        ancestors,
    }))
}

fn stage_row_from(row: &PgRow) -> StoreResult<TaskStageRow> {
    let detail: Option<&str> = row.try_get("detail")?;
    Ok(TaskStageRow {
        task_id: row.try_get::<Uuid, _>("task_id")?.into(),
        stage: parse_text(row.try_get("stage")?)?,
        reached_at: row.try_get("reached_at")?,
        implied: row.try_get("implied")?,
        signal_id: row.try_get("signal_id")?,
        detail: detail
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| StoreError::Corrupt(format!("stage detail: {e}")))?,
    })
}

/// Whether `plan` is the task's newest plan message. Read in a statement of its own after
/// the row lock: under READ COMMITTED a guard subquery inside the UPDATE would keep the
/// snapshot taken before it queued on the lock, so a resubmission that held the lock (and
/// wrote a newer plan) would go unseen.
async fn is_latest_plan(
    conn: &mut PgConnection,
    task: TaskId,
    plan: MessageId,
) -> StoreResult<bool> {
    let latest: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM messages WHERE task_id = $1 AND kind = 'plan'
          ORDER BY seq DESC LIMIT 1",
    )
    .bind(task.as_uuid())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(latest == Some(plan.as_uuid()))
}

async fn apply_project_delivery(
    conn: &mut PgConnection,
    d: &ProjectDelivery,
    token: Option<TokenId>,
    unblock: Option<UnblockRule>,
) -> StoreResult<StagesApplied> {
    // Lock order: every child change locks the child, then its parent (`parent_step`).
    // Lock the delivering rows in leaf-first order before any parent is touched.
    let candidates: Vec<Uuid> = sqlx::query_scalar(DELIVERING_LEAF_FIRST_SQL)
        .bind(d.project_id.as_uuid())
        .fetch_all(&mut *conn)
        .await?;
    let mut delivering = Vec::new();
    for id in candidates {
        let still: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM tasks WHERE id = $1 AND status = 'delivering' FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        delivering.extend(still.map(TaskId::from));
    }
    let (mut moved, mut finished) = (Vec::new(), Vec::new());
    for id in delivering {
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
                SET status = 'done', done_at = $1, version = version + 1, updated_at = $1,
                    acked_at = CASE WHEN ",
            top_acked!("$2"),
            " THEN $1 ELSE acked_at END
              WHERE id = $2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(d.updated_at)
        .bind(state.task.as_uuid())
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        if let Some(task) = done {
            let event = stages_delivered_event(task.id, d);
            push_moved(&mut moved, task.clone());
            let mut ancestors = Vec::new();
            let closed = record_event_into(conn, &task, &event, token, &mut ancestors).await?;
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
        super::tasks::enqueue_source_lifecycle_in(conn, task, d.updated_at).await?;
    }
    let unblocked = unblock_done(conn, &moved, d.updated_at, Actor::Human, token, unblock).await?;
    Ok(StagesApplied {
        stages: d.stages.clone(),
        moved,
        finished,
        unblocked,
    })
}

impl PostgresStore {
    async fn enqueue_pr_closes_effects(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        req: &LinkPrRequest,
    ) -> StoreResult<()> {
        let Some(number) = req.pr.number else {
            return Ok(());
        };
        let refs = sqlx::query("SELECT host,external_id,canonical_url,metadata_json FROM external_refs WHERE task_id=$1 AND source='github'")
            .bind(req.task.as_uuid()).fetch_all(&mut **tx).await?;
        for r in refs {
            let host: String = r.try_get("host")?;
            let external_id: String = r.try_get("external_id")?;
            let url: String = r.try_get("canonical_url")?;
            let metadata: serde_json::Value = r.try_get("metadata_json")?;
            let repo = metadata["repository"].as_str().unwrap_or_default();
            let issue = metadata["number"].as_i64().unwrap_or_default();
            if repo.is_empty() || issue <= 0 {
                continue;
            }
            let payload = serde_json::json!({"repository":repo,"issue_number":issue,"issue_url":url,"pr_repository":req.pr.repo,"pr_number":number});
            let (id, effect_key) = (
                Uuid::new_v4(),
                format!(
                    "task:{}:pr:{}:{}:related:{}",
                    req.task, req.pr.repo, number, issue
                ),
            );
            let n = sqlx::query("INSERT INTO task_source_effects (id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES ($1,'github',$2,$3,$4,'update_pr_related',$5,$6,$6) ON CONFLICT (scope_id,effect_key) DO NOTHING")
                .bind(id).bind(host).bind(external_id)
                .bind(&effect_key).bind(payload).bind(req.now)
                .execute(&mut **tx).await?.rows_affected();
            if n == 1 {
                super::task_sources::enqueue_task_source_queue(
                    tx,
                    id,
                    "update_pr_related",
                    &effect_key,
                    req.now,
                    req.now,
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
        sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery
             WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)"
        ))
        .bind(project.as_uuid())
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
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): finishing a task locks the tasks waiting on it.
        task_lock(&mut tx).await?;
        // A project folded by a merge stores its settings on the project it moved into.
        let d = &ProjectDelivery {
            project_id: live_project(&mut tx, d.project_id).await?,
            ..d.clone()
        };
        // The upsert locks the settings row, so two saves for one project run one after the
        // other and each recomputes against its own stages.
        upsert_delivery(&mut tx, d).await?;
        let applied = apply_project_delivery(&mut tx, d, token, unblock).await?;
        tx.commit().await?;
        Ok(applied)
    }

    pub(super) async fn reconcile_project_delivery(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        let mut tx = begin(&self.db).await?;
        // Match settings saves' lock order: the task completion lock first, then the
        // project's current settings row, then children before parents.
        task_lock(&mut tx).await?;
        let project = live_project(&mut tx, project).await?;
        let Some(mut delivery) = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE project_id = $1 FOR SHARE"
        ))
        .bind(project.as_uuid())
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
        let applied = apply_project_delivery(&mut tx, &delivery, None, unblock).await?;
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
        let mut tx = begin(&self.db).await?;
        // As a settings save: the task completion lock first. Then the settings and config
        // locks, shared, the order `apply_settings_pack` takes them: no setting or config file
        // of the scope can change until this commits, so the values resolved here are the
        // ones in force when the row is written.
        task_lock(&mut tx).await?;
        let project = live_project(&mut tx, project).await?;
        super::common::scope_lock_shared(&mut tx, super::settings::SETTINGS_LOCK).await?;
        super::common::scope_lock_shared(&mut tx, super::common::CONFIG_LOCK).await?;
        let key: String = sqlx::query_scalar("SELECT key FROM projects WHERE id = $1")
            .bind(project.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery WHERE project_id = $1 FOR UPDATE"
        ))
        .bind(project.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(delivery_from)
        .transpose()?;
        let effective = Self::project_effective(&mut tx, project).await?;
        let Some(d) = crate::store::synced_delivery(&effective, project, &key, row, now, force)
        else {
            tx.rollback().await?;
            return Ok(None);
        };
        upsert_delivery(&mut tx, &d).await?;
        let applied = apply_project_delivery(&mut tx, &d, None, unblock).await?;
        tx.commit().await?;
        Ok(Some(applied))
    }

    pub(super) async fn resume_late_links(
        &self,
        host: &str,
        now: OffsetDateTime,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<Task>> {
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`), as for a link: the parent rule may move parents.
        task_lock(&mut tx).await?;
        let rows: Vec<(Uuid, String, bool)> = sqlx::query_as(LATE_DONE_SQL.as_str())
            .bind(since)
            .bind(host)
            .fetch_all(&mut *tx)
            .await?;
        let mut moved = Vec::new();
        let mut last = None;
        for (id, url, late) in &rows {
            // Rows come newest link first per task: the first names the PR.
            if last == Some(*id) {
                continue;
            }
            last = Some(*id);
            let Some(row) = sqlx::query(RESUME_LATE_SQL.as_str())
                .bind(now)
                .bind(id)
                .bind(since)
                .bind(host)
                .fetch_optional(&mut *tx)
                .await?
            else {
                continue;
            };
            let task = task_from(&row)?;
            let event = late_link_resumed_event(task.id, url, *late, now);
            moved.push(record_link(&mut tx, task, &event, None).await?);
        }
        tx.commit().await?;
        Ok(moved)
    }

    pub(super) async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): a subtask's link locks its parent too, and a
        // delivering parent's link may move its own parent.
        task_lock(&mut tx).await?;
        let outcome = link_locked(&mut tx, req).await?;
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
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`), as for `link_pr`: the link may lock a parent, and
        // the transition may unblock waiting tasks.
        task_lock(&mut tx).await?;
        let outcome = link_locked(&mut tx, link).await?;
        if !link_applies(&outcome) {
            tx.rollback().await?;
            return Ok(LinkedTransition::LinkRefused(outcome));
        }
        self.enqueue_pr_closes_effects(&mut tx, link).await?;
        let Some(transitioned) = transition_in(&mut tx, req, None).await? else {
            // The link is rolled back with the transition that did not apply.
            tx.rollback().await?;
            return Ok(LinkedTransition::Missed);
        };
        super::tasks::enqueue_source_lifecycle_in(&mut tx, &transitioned.task, req.now).await?;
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
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): a subtask's unlink locks its parent too.
        task_lock(&mut tx).await?;
        // Then the row, so the PRs read below are the ones the guarded update applies to.
        if task_locked(&mut tx, task).await?.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }
        let stack = prs_of(&mut tx, task).await?;
        let Some(previous) = stack.iter().find(|p| p.url == url).cloned() else {
            tx.rollback().await?;
            return Ok(None);
        };
        let updated = sqlx::query(UNLINK_SQL)
            .bind(now)
            .bind(task.as_uuid())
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
        sqlx::query("DELETE FROM task_prs WHERE task_id = $1 AND url = $2")
            .bind(task.as_uuid())
            .bind(url)
            .execute(&mut *tx)
            .await?;
        drop_pr_reservations(&mut tx, task, &previous).await?;
        if let Some(n) = previous.number {
            // Its merge no longer has this task's relations.
            super::delivery_merges::relink_merges(&mut tx, &[(previous.repo.clone(), n)]).await?;
        }
        let event = pr_unlinked_event(task, &previous, actor, now);
        record_event(&mut tx, &updated, &event, token).await?;
        tx.commit().await?;
        Ok(Some(previous))
    }

    pub(super) async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        let mut conn = self.db.read().await?;
        pr_of(&mut conn, task).await
    }

    pub(super) async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        let ids: Vec<Uuid> = tasks.iter().map(|t| t.as_uuid()).collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE task_id = ANY($1) ORDER BY task_id::text"
        ))
        .bind(&ids)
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
        let ids: Vec<uuid::Uuid> = ids.iter().map(|i| i.as_uuid()).collect();
        let mut rows = sqlx::query(
            "SELECT task_id, stage, reached_at, implied, signal_id, detail::text AS detail
               FROM task_stages WHERE task_id = ANY($1)",
        )
        .bind(ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(stage_row_from)
        .collect::<StoreResult<Vec<_>>>()?;
        rows.sort_by_key(|r| (r.task_id, r.stage));
        Ok(rows)
    }

    pub(super) async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        let mut rows = sqlx::query(
            "SELECT task_id, stage, reached_at, implied, signal_id, detail::text AS detail
               FROM task_stages WHERE task_id = $1",
        )
        .bind(task.as_uuid())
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
        let ids: Vec<Uuid> = parents.iter().map(|t| t.as_uuid()).collect();
        sqlx::query(
            "SELECT t.parent_id, s.task_id, s.stage, s.reached_at, s.implied, s.signal_id,
                    s.detail::text AS detail
               FROM task_stages s JOIN tasks t ON t.id = s.task_id
              WHERE t.parent_id = ANY($1) AND s.stage = 'released' AND NOT s.implied
              ORDER BY s.reached_at DESC, s.task_id",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| {
            Ok((
                r.try_get::<Uuid, _>("parent_id")?.into(),
                stage_row_from(r)?,
            ))
        })
        .collect()
    }

    pub(super) async fn released_stranded(&self) -> StoreResult<Vec<(Task, bool)>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            ", EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id) AS has_pr
             FROM tasks
             WHERE scope_id = axl_current_scope()
               AND status IN ('open', 'claimed', 'blocked', 'review')
               AND EXISTS (SELECT 1 FROM project_delivery d
                            WHERE d.project_id = tasks.project_id AND d.stages <> '[]'::jsonb)
               AND (EXISTS (SELECT 1 FROM task_stages s
                             WHERE s.task_id = tasks.id
                               AND s.stage IN ('in_pr', 'merged', 'released', 'deployed'))
                    OR (NOT EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id)
                        AND EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id = tasks.id)))
               AND NOT EXISTS (SELECT 1 FROM task_prs p
                                WHERE p.task_id = tasks.id AND p.state = 'open')
               AND NOT EXISTS (SELECT 1 FROM tasks c
                                WHERE c.parent_id = tasks.id
                                  AND c.status NOT IN ('done', 'cancelled'))
             ORDER BY created_at, id"
        ))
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
        let t = &req.transition;
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): the wait lock before any row lock, since the
        // completion may unblock waiting tasks or lock a parent.
        task_lock(&mut tx).await?;
        // The project's settings row first, shared: `set_project_delivery` takes it
        // exclusively (its upsert) before it locks any task, so a save either committed
        // before these stages are read or waits for this commit and then recomputes the
        // task. Same order as that save (settings row, then tasks), so no deadlock. With no
        // settings row there is nothing to lock: stages are off, and what completion
        // decides then (`done`, or `delivering` behind a delivering child) is also what a
        // concurrent first save's recompute would leave, so no task is stranded.
        let project: Option<Uuid> =
            sqlx::query_scalar("SELECT project_id FROM tasks WHERE id = $1")
                .bind(t.task.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(project) = project {
            sqlx::query("SELECT 1 FROM project_delivery WHERE project_id = $1 FOR SHARE")
                .bind(project)
                .fetch_optional(&mut *tx)
                .await?;
        }
        // Then the task: the PR, the stages and the children are read in statements of
        // their own, and a child changing concurrently either committed before (and is read
        // here) or queues on this row and runs the parent rule after this commit.
        let Some(task) = task_locked(&mut tx, t.task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        // The guardrail gate's push, read under the task's row lock (`record_push` updates
        // that row, so it waits for this commit).
        if let Some(total) = task.expected_prs {
            // Explicit task_complete closes the declaration in the same transaction.
            // System completion (including the released sweep) must earn it.
            if matches!(t.event.actor, Actor::Agent(..)) && !req.released_only {
                sqlx::query("UPDATE tasks SET expected_prs = NULL WHERE id = $1")
                    .bind(task.id.as_uuid())
                    .execute(&mut *tx)
                    .await?;
            } else if !stack_ready(&mut tx, task.id, total).await? {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        if let Some(expected) = &req.child_specs
            && child_spec_guards(&mut tx, task.id).await? != *expected
        {
            tx.rollback().await?;
            return Ok(None);
        }
        if let Some(expected) = &req.push_head {
            let head: Option<String> = sqlx::query_scalar(
                "SELECT pushed_head FROM tasks WHERE scope_id = axl_current_scope() AND id = $1",
            )
            .bind(task.id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            if head != *expected {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        if let Some(plan) = t.latest_plan
            && !is_latest_plan(&mut tx, task.id, plan).await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let stages = project_stages(&mut tx, task.project_id).await?;
        let mut has_pr = pr_of(&mut tx, task.id).await?.is_some();
        let mut linked = None;
        // `links` is only linked in a project with stages; without, completion is as today.
        if !has_pr
            && !stages.is_empty()
            && let Some(link) = &req.link
        {
            has_pr = insert_pr(&mut tx, &task, link, req.transition.now).await?;
            linked = has_pr.then_some(link);
        }
        // The task's own stage is its `task_stages` (see `ParentState`); a link made here
        // reaches In PR.
        let mut own = own_stage(&mut tx, task.id).await?;
        if linked.is_some() {
            own = own.max(Some(DeliveryStage::InPr));
        }
        let children = child_states(&mut tx, task.id).await?;
        if req.released_only {
            let open: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM task_prs
                                 WHERE scope_id = axl_current_scope() AND task_id = $1
                                   AND state = 'open')",
            )
            .bind(task.id.as_uuid())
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
        let Some(transitioned) = transition_in(&mut tx, &finish, stage).await? else {
            // Nothing applies, the link included.
            tx.rollback().await?;
            return Ok(None);
        };
        super::tasks::enqueue_source_lifecycle_in(&mut tx, &transitioned.task, t.now).await?;
        if let Some(link) = linked {
            insert_stage(&mut tx, task.id, DeliveryStage::InPr, t.now).await?;
            let event = pr_linked_event(task.id, &link.url, t.event.actor, t.now);
            insert_event(&mut tx, &event, t.token).await?;
        }
        tx.commit().await?;
        Ok(Some(Completed {
            transitioned,
            target,
        }))
    }

    pub(super) async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>> {
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): finishing a task locks the tasks waiting on it.
        task_lock(&mut tx).await?;
        let moved = advance_locked(&mut tx, m).await?;
        if let Some(moved) = &moved {
            for task in std::iter::once(&moved.task).chain(&moved.ancestors) {
                super::tasks::enqueue_source_lifecycle_in(&mut tx, task, m.now).await?;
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
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): finishing a task locks the tasks waiting on it.
        task_lock(&mut tx).await?;
        // The guarded update locks the task row before the parent rule locks its parent.
        let done = sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = $1, version = version + 1, updated_at = $1,
                    acked_at = CASE WHEN ",
            top_acked!("$2"),
            " THEN $1 ELSE acked_at END
              WHERE id = $2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(now)
        .bind(task.as_uuid())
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
            record_event_into(&mut tx, &done, &event, token, &mut moved).await?;
        let mut finished = vec![done.clone()];
        finished.extend(moved.iter().cloned());
        let unblocked = unblock_done(&mut tx, &finished, now, actor, token, unblock).await?;
        let transitioned = Transitioned {
            task: done,
            children_complete,
            unblocked,
            ancestors: moved,
        };
        super::tasks::enqueue_source_lifecycle_in(&mut tx, &transitioned.task, now).await?;
        tx.commit().await?;
        Ok(Some(transitioned))
    }

    pub(super) async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "INSERT INTO delivery_signals
                 (id, project_id, kind, source, version, sha, environment, url, delivery_id,
                  outcome, matched, received_at)
             VALUES ($1, COALESCE((SELECT merged_into FROM projects WHERE id = $2), $2), $3, $4,
                     $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT DO NOTHING",
        )
        .bind(s.id)
        .bind(s.project_id.as_uuid())
        .bind(s.kind.as_str())
        .bind(s.source.as_str())
        .bind(&s.version)
        .bind(&s.sha)
        .bind(&s.environment)
        .bind(&s.url)
        .bind(&s.delivery_id)
        .bind(s.outcome.as_str())
        .bind(i32::try_from(s.matched).unwrap_or(i32::MAX))
        .bind(s.received_at)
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
