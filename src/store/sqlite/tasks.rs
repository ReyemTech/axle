//! Tasks: insert, read, list, claim, transition, edit, events and leases.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::domain::{
    Actor, AgentId, DependUntil, Eligibility, Message, ProjectId, SessionId, Task, TaskEvent,
    TaskEventKind, TaskId, TaskStatus, TokenId,
};
use crate::settings::{Effective, FileLayer, FileLayers, StoredSetting};
use crate::store::requirements_editable;
use crate::store::{
    AddProjectsRequest, Blocker, CapabilityProfile, ClaimAttempt, ClaimRequest, Claimable,
    Claimant, Cover, DUPLICATE_DONE_CAP, DUPLICATE_DONE_WINDOW, DUPLICATE_LIVE_PER_STATUS,
    DuplicateCandidate, EditRequest, InsertParentRequest, MoveRequest, Moved, ParentInserted,
    PriorityOutcome, PriorityRequest, ProjectsAdded, RankWrite, RequirementsOutcome,
    RequirementsRequest, ReviseTaskEstimateRequest, StaleRelease, StartRequest, StoreError,
    StoreResult, SubtreeDone, SubtreeDoneRequest, TaskActivity, TaskFilter, TaskInsert, TaskOrder,
    TaskRequirements, TransitionRequest, Transitioned, UnblockRule, claim_event, edit_payload,
    eligible, incapable_requirements, like_pattern, parent_above_rows, parent_sweep_source,
    priority_note, priority_payload, projects_added_note, projects_added_payload,
    requirements_payload, started_payload, subtree_step,
};

use super::SqliteStore;
use super::common::{
    insert_blocked_by, insert_event, insert_message, insert_task_row, live_agent, live_project,
    live_task, opt_ts, opt_uuid, parse_text, record_event, sweep_parent, task_from, task_locked,
    transition_in, ts, unsatisfied_in, uuid_of, write_task_rows,
};

type PreviousTaskEdit = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
);

async fn nesting_setting_in(
    tx: &mut SqliteConnection,
    in_scope: &str,
    scope: &str,
) -> StoreResult<Option<StoredSetting>> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT value FROM settings WHERE scope_id = ?1 AND scope = ?2 AND key = 'work.task_nesting_limit'",
    )
    .bind(in_scope)
    .bind(scope)
    .fetch_optional(&mut *tx)
    .await?;
    row.map(|value| {
        Ok(StoredSetting {
            key: "work.task_nesting_limit".into(),
            value: serde_json::from_str(&value)
                .map_err(|e| StoreError::Corrupt(format!("setting value: {e}")))?,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            updated_by: "system".into(),
        })
    })
    .transpose()
}

async fn nesting_layer_in(
    tx: &mut SqliteConnection,
    in_scope: &str,
    project: Option<String>,
    path: &'static str,
) -> StoreResult<Option<FileLayer>> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT commit_sha, parsed_json FROM config_snapshots
          WHERE scope_id = ?1 AND project_id IS ?2 AND path = ?3 AND state = 'applied'
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(in_scope)
    .bind(project)
    .bind(path)
    .fetch_optional(&mut *tx)
    .await?;
    row.map(|(commit, parsed)| {
        let parsed = parsed
            .map(|text| serde_json::from_str(&text))
            .transpose()
            .map_err(|e| StoreError::Corrupt(format!("config snapshot: {e}")))?;
        Ok(FileLayer::from_parsed(commit, parsed.as_ref()))
    })
    .transpose()
}

async fn nesting_limit_in(
    tx: &mut SqliteConnection,
    in_scope: &str,
    project_id: ProjectId,
) -> StoreResult<u32> {
    let user = nesting_setting_in(tx, in_scope, "user")
        .await?
        .into_iter()
        .collect::<Vec<_>>();
    let project = nesting_setting_in(tx, in_scope, &project_id.to_string())
        .await?
        .into_iter()
        .collect::<Vec<_>>();
    let workspace = nesting_layer_in(tx, in_scope, None, "axle.toml").await?;
    let repo = nesting_layer_in(
        tx,
        in_scope,
        Some(project_id.to_string()),
        ".axle/config.toml",
    )
    .await?;
    Ok(
        Effective::resolve_layers(&user, Some(&project), &FileLayers { workspace, repo })
            .task_nesting_limit(),
    )
}

pub(super) async fn enqueue_source_lifecycle_in(
    tx: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let (key, kind) = match task.status {
        TaskStatus::Claimed => ("started", "comment_started"),
        TaskStatus::Done => ("completed", "comment_completed_close"),
        TaskStatus::Cancelled => ("cancelled", "comment_cancelled_close"),
        _ => return Ok(()),
    };
    let close = if task.status == TaskStatus::Cancelled {
        sqlx::query_scalar::<_, bool>("SELECT COALESCE((SELECT close_issue_on_cancel FROM standing_jobs WHERE scope_id = ?1 AND id = (SELECT standing_job_id FROM tasks WHERE scope_id = ?1 AND id = ?2)), 0)").bind(in_scope).bind(task.id.to_string()).fetch_one(&mut *tx).await?
    } else {
        true
    };
    if !close {
        return Ok(());
    }
    let reason: Option<String> = if task.status == TaskStatus::Cancelled {
        sqlx::query_scalar::<_, Option<String>>("SELECT note FROM task_events WHERE scope_id = ?1 AND task_id = ?2 AND kind IN ('cancelled', 'child_cancelled', 'request_declined') ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind(in_scope)
            .bind(task.id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .flatten()
    } else {
        None
    };
    let refs = sqlx::query("SELECT source,host,external_id,canonical_url,metadata_json FROM external_refs WHERE scope_id = ?1 AND task_id=?2")
        .bind(in_scope).bind(task.id.to_string()).fetch_all(&mut *tx).await?;
    for r in refs {
        let source: String = r.try_get("source")?;
        if source != "github" {
            continue;
        }
        let host: String = r.try_get("host")?;
        let external_id: String = r.try_get("external_id")?;
        let url: String = r.try_get("canonical_url")?;
        let metadata: String = r.try_get("metadata_json")?;
        let payload = serde_json::json!({"task_id": task.id, "task_title": task.title, "url": url, "reason": reason.clone(), "metadata": serde_json::from_str::<serde_json::Value>(&metadata).unwrap_or_default()}).to_string();
        let (id, effect_key, at) = (
            uuid::Uuid::new_v4().to_string(),
            format!("task:{}:{key}:{host}:{external_id}", task.id),
            ts::enc(now),
        );
        let n = sqlx::query("INSERT OR IGNORE INTO task_source_effects (scope_id,id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES (?1,?2,'github',?3,?4,?5,?6,?7,?8,?8)")
            .bind(in_scope).bind(&id).bind(&host).bind(&external_id)
            .bind(&effect_key)
            .bind(kind).bind(payload).bind(&at)
            .execute(&mut *tx).await?.rows_affected();
        if n == 1 {
            super::task_sources::enqueue_task_source_queue(
                &mut *tx,
                in_scope,
                &id,
                kind,
                &effect_key,
                &at,
                &at,
            )
            .await?;
        }
    }
    Ok(())
}

/// Task ids as the JSON array `json_each` reads.
pub(super) fn listed(ids: &[TaskId]) -> String {
    serde_json::to_string(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
        .expect("strings serialize")
}

/// `req` with its claimant's agent and home project resolved.
async fn live_claim(
    c: &mut SqliteConnection,
    in_scope: &str,
    req: &ClaimRequest,
) -> StoreResult<ClaimRequest> {
    let mut req = req.clone();
    req.claimant.agent = live_agent(c, in_scope, req.claimant.agent).await?;
    if let Some(p) = req.claimant.project {
        req.claimant.project = Some(live_project(c, in_scope, p).await?);
    }
    Ok(req)
}

pub(super) fn event_from(row: &SqliteRow) -> StoreResult<TaskEvent> {
    let payload: Option<&str> = row.try_get("payload")?;
    Ok(TaskEvent {
        id: uuid_of(row.try_get("id")?)?,
        task_id: uuid_of(row.try_get("task_id")?)?,
        at: ts::dec(row.try_get("created_at")?)?,
        actor: Actor::from_ids(
            opt_uuid(row, "actor_agent_id")?,
            opt_uuid(row, "actor_session_id")?,
        ),
        kind: TaskEventKind::from_stored(row.try_get("kind")?),
        note: row.try_get("note")?,
        payload: payload
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| StoreError::Corrupt(format!("event payload: {e}")))?,
    })
}

/// The `WHERE` shared by `list_tasks` and `count_tasks` (everything but the `after` cursor).
/// `?1` is the scope, `?6` top_level, `?7` the done mode (`any`/`unseen`/`auto`), `?8` its
/// cutoffs as JSON (`{"*": since, "<project id>": since}`, see `TaskFilter::done_parts`), `?9`
/// the title LIKE pattern (backslash escapes), `?10` the exact priority, `?11` the minimum
/// priority's rank.
macro_rules! task_where {
    () => {
        concat!(
            "(?2 IS NULL OR project_id = ?2
                    OR EXISTS (SELECT 1 FROM task_projects tp
                               WHERE tp.scope_id = ?1 AND tp.task_id = tasks.id
                                 AND tp.project_id = ?2))
               AND (?3 IS NULL OR status = ?3)
               AND (?4 IS NULL OR owner_agent_id = ?4)
               AND (?5 IS NULL OR parent_id = ?5)
               AND (?6 = 0 OR parent_id IS NULL)
               AND (status <> 'done' OR ?7 = 'any'
                    OR (acked_at IS NULL
                        AND ((?7 = 'unseen' AND done_at >= COALESCE(
                                  json_extract(?8, '$.\"' || project_id || '\"'),
                                  json_extract(?8, '$.\"*\"')))
                             OR (?7 = 'auto' AND done_at < COALESCE(
                                  json_extract(?8, '$.\"' || project_id || '\"'),
                                  json_extract(?8, '$.\"*\"'))))))
               AND (?9 IS NULL OR title LIKE ?9 ESCAPE '\\')
               AND (?10 IS NULL OR priority = ?10)
               AND (?11 IS NULL OR ",
            priority_rank!(),
            " >= ?11)
               AND (?12 = 0 OR status <> 'backlog')
               AND (?13 = 0 OR plan_only = 1)"
        )
    };
}

/// The rule under which the running task `t` takes a new parent above it for a new subtask
/// (see `Store::insert_parent_above`), on top of being `claimed` or `blocked`: held, no
/// subtasks, never moved under a new parent, and work of its own (a `message` post by its
/// owning agent after that agent first claimed it, a linked pull request, or a workspace its
/// holder set). A task whose own plan was approved takes its step subtasks directly unless it
/// has a linked pull request: after the approval its holder always posts and sets a workspace.
/// Message and event authors may be folded agents, so they resolve through `merged_into`.
/// `?1` is the scope.
macro_rules! parent_above_rule {
    () => {
        "t.owner_session_id IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.scope_id = ?1 AND c.parent_id = t.id)
         AND NOT EXISTS (SELECT 1 FROM task_events e
                          WHERE e.scope_id = ?1 AND e.task_id = t.id
                            AND e.kind = 'moved_under_new_parent')
         AND (EXISTS (SELECT 1 FROM messages m
                        LEFT JOIN agents ma ON ma.scope_id = ?1 AND ma.id = m.from_agent_id
                       WHERE m.scope_id = ?1 AND m.task_id = t.id AND m.kind = 'message'
                         AND COALESCE(ma.merged_into, m.from_agent_id) = t.owner_agent_id
                         AND m.created_at > (
                             SELECT MIN(e.created_at) FROM task_events e
                               LEFT JOIN agents ea ON ea.scope_id = ?1 AND ea.id = e.actor_agent_id
                              WHERE e.scope_id = ?1 AND e.task_id = t.id
                                AND e.kind IN ('claimed', 'lease_expired_takeover')
                                AND COALESCE(ea.merged_into, e.actor_agent_id)
                                    = t.owner_agent_id))
              OR EXISTS (SELECT 1 FROM task_prs p WHERE p.scope_id = ?1 AND p.task_id = t.id)
              OR EXISTS (SELECT 1 FROM task_workspaces w
                          WHERE w.scope_id = ?1 AND w.task_id = t.id AND w.explicit = 1
                            AND w.pin_session = t.owner_session_id))
         AND (NOT (t.requires_plan = 1 AND t.plan_state = 'approved')
              OR EXISTS (SELECT 1 FROM task_prs p WHERE p.scope_id = ?1 AND p.task_id = t.id))"
    };
}

/// The statement `list_tasks` runs for `filter`. SQLite plans a statement once, so a filter
/// written as `?5 IS NULL OR parent_id = ?5` can never use an index: each statement repeats
/// the filter it was chosen for as a plain condition in front (`parent_id = ?5`, or
/// `status = ?3`), which the planner can match to `tasks_parent` or `tasks_scope_status`.
/// A literal `status = 'done'` lets the planner use the partial index `tasks_done`;
/// `TaskOrder::DoneNewest` is only meaningful for done rows, so it always carries the
/// literal. Public (hidden) so a test can `EXPLAIN` it.
#[doc(hidden)]
pub fn list_tasks_sql(filter: &TaskFilter) -> &'static str {
    macro_rules! list_sql {
        ($lead:literal, $tail:expr) => {
            concat!(
                "SELECT ",
                task_cols!(),
                " FROM tasks WHERE scope_id = ?1 AND ",
                $lead,
                task_where!(),
                $tail
            )
        };
    }
    macro_rules! list_sql_by_status {
        ($tail:expr) => {
            concat!(
                "SELECT ",
                task_cols!(),
                " FROM tasks INDEXED BY tasks_scope_status WHERE scope_id = ?1
                   AND status = ?3 AND ",
                task_where!(),
                $tail
            )
        };
    }
    macro_rules! list_sql_by_parent {
        ($tail:expr) => {
            concat!(
                "SELECT ",
                task_cols!(),
                " FROM tasks INDEXED BY tasks_parent WHERE scope_id = ?1
                   AND parent_id = ?5 AND ",
                task_where!(),
                $tail
            )
        };
    }
    macro_rules! created {
        () => {
            " AND (?14 IS NULL
                    OR (created_at, id) > (SELECT created_at, id FROM tasks
                                            WHERE scope_id = ?1 AND id = ?14))
                 ORDER BY created_at, id
                 LIMIT ?15"
        };
    }
    let done = filter.status == Some(TaskStatus::Done);
    match (
        filter.order,
        done,
        filter.parent.is_some(),
        filter.status.is_some(),
    ) {
        (TaskOrder::DoneNewest, _, _, _) => list_sql!(
            "status = 'done' AND ",
            " AND (?14 IS NULL
                    OR (done_at, id) < (SELECT done_at, id FROM tasks
                                         WHERE scope_id = ?1 AND id = ?14))
                 ORDER BY done_at DESC, id DESC
                 LIMIT ?15"
        ),
        (TaskOrder::FinishedNewest, _, _, _) => list_sql!(
            "status IN ('done', 'cancelled') AND ",
            " AND (?14 IS NULL
                    OR (COALESCE(done_at, (SELECT e.created_at FROM task_events e
                                            WHERE e.scope_id = ?1
                                              AND e.task_id = tasks.id
                                              AND e.kind IN ('cancelled', 'request_declined')
                                            ORDER BY e.created_at DESC, e.id DESC LIMIT 1)), id)
                       < (SELECT COALESCE(cursor_task.done_at,
                                          (SELECT e.created_at FROM task_events e
                                            WHERE e.scope_id = ?1
                                              AND e.task_id = cursor_task.id
                                              AND e.kind IN ('cancelled', 'request_declined')
                                            ORDER BY e.created_at DESC, e.id DESC LIMIT 1)),
                                 cursor_task.id
                            FROM tasks cursor_task WHERE cursor_task.scope_id = ?1
                              AND cursor_task.id = ?14))
                 ORDER BY COALESCE(done_at, (SELECT e.created_at FROM task_events e
                                              WHERE e.scope_id = ?1
                                                AND e.task_id = tasks.id
                                                AND e.kind IN ('cancelled', 'request_declined')
                                              ORDER BY e.created_at DESC, e.id DESC LIMIT 1)) DESC,
                          id DESC
                 LIMIT ?15"
        ),
        (TaskOrder::Created, _, true, _) => list_sql_by_parent!(created!()),
        (TaskOrder::Created, true, false, _) => list_sql!("status = 'done' AND ", created!()),
        (TaskOrder::Created, false, false, true) => list_sql_by_status!(created!()),
        (TaskOrder::Created, false, false, false) => list_sql!("", created!()),
    }
}

/// The statement `count_tasks` runs for `filter` (same `status = 'done'` literal rule).
#[doc(hidden)]
pub fn count_tasks_sql(filter: &TaskFilter) -> &'static str {
    if filter.status == Some(TaskStatus::Done) {
        concat!(
            // Named: every `tasks` index now leads with `scope_id`, and with no statistics
            // the planner may take another one that matches the scope alone.
            "SELECT COUNT(*) FROM tasks INDEXED BY tasks_done
              WHERE scope_id = ?1 AND status = 'done' AND ",
            task_where!()
        )
    } else if filter.status.is_some() {
        // The Pulse counts backlog tasks once a snapshot: a plain `status = ?3` in front lets
        // it use `tasks_scope_status`.
        concat!(
            "SELECT COUNT(*) FROM tasks INDEXED BY tasks_scope_status
              WHERE scope_id = ?1 AND status = ?3 AND ",
            task_where!()
        )
    } else {
        concat!(
            "SELECT COUNT(*) FROM tasks WHERE scope_id = ?1 AND ",
            task_where!()
        )
    }
}

/// `store::eligible` as SQL over the `tasks` row in scope, for picking a candidate in
/// `claim_next_task` (the claim itself decides with `store::eligible`). Binds `?4` harness,
/// `?5` host, `?6` and `?7` home project (`?1` is the scope).
macro_rules! eligible {
    () => {
        "COALESCE((eligible_harness IS NULL OR eligible_harness = ?4)
                  AND (eligible_host IS NULL OR eligible_host = ?5)
                  AND (project_id = ?6 OR EXISTS (SELECT 1 FROM task_projects tp
                                                  WHERE tp.scope_id = ?1
                                                    AND tp.task_id = tasks.id
                                                    AND tp.project_id = ?7)), 0)"
    };
}

/// The tasks `claim_next_task` picks from: the project's open work and abandoned (expired)
/// claims the claimant is eligible for and no unsatisfied blocker gates, on `tasks` already
/// filtered on the scope `?1`. Binds, in order: scope, project, now, then `eligible!`'s
/// harness, host, home project, home project, and the claimant agent at the position the
/// caller passes (`requirements_clear!`). `claimable_tasks` lists the same set.
macro_rules! claimable {
    ($agent:literal, $token:literal) => {
        concat!(
            "project_id = ?2
             AND (status = 'open'
                  OR (status IN ('claimed', 'planning') AND lease_expires_at < ?3))
             AND ",
            eligible!(),
            " AND ",
            claim_gate!(),
            " AND ",
            requirements_clear!($agent),
            " AND ",
            unreserved!($token)
        )
    };
}

/// No live fleet run reserves the `tasks` row in scope against the claimant, whose token is
/// bound at `$token`: a run's own token passes (plan §5.2).
macro_rules! unreserved {
    ($token:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM fleet_runs fr
                          WHERE fr.scope_id = ?1 AND fr.task_id = tasks.id
                            AND fr.status IN ('queued', 'claimed', 'preparing', 'running')
                            AND fr.run_token_id IS NOT ",
            $token,
            ")"
        )
    };
}

/// `store::incapable_requirements` is empty, as SQL over the `tasks` row in scope: the
/// claimant agent (bound at `$agent`) declares none of the task's explicit requirements
/// `incapable`. Unknown or undeclared capabilities pass. The claim itself decides with the
/// Rust rule (`requirements_met`); this keeps `claim_next_task` and `claimable_tasks` to
/// the same set.
macro_rules! requirements_clear {
    ($agent:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM agents ca, json_each(ca.capabilities_json) cp,
                                   json_each(tasks.requirements_json) cr
                          WHERE ca.scope_id = ?1 AND ca.id = ",
            $agent,
            " AND cp.key = cr.value
                            AND json_extract(cp.value, '$.state') = 'incapable')"
        )
    };
}

/// The task requirement hard gate, read in the claim's transaction: the claimant declares
/// none of `requirements` incapable (`store::incapable_requirements`). Unknown passes.
async fn requirements_met(
    conn: &mut SqliteConnection,
    in_scope: &str,
    agent: AgentId,
    requirements: &TaskRequirements,
) -> StoreResult<bool> {
    if requirements.is_empty() {
        return Ok(true);
    }
    let stored: Option<String> =
        sqlx::query_scalar("SELECT capabilities_json FROM agents WHERE scope_id = ?1 AND id = ?2")
            .bind(in_scope)
            .bind(agent.to_string())
            .fetch_optional(&mut *conn)
            .await?;
    let profile = stored
        .as_deref()
        .map(CapabilityProfile::from_stored)
        .unwrap_or_default();
    Ok(incapable_requirements(requirements, &profile).is_empty())
}

/// `clear_block!`, except where `$keep` (a bound boolean) holds: a fleet follow-up that keeps
/// a `blocked` task blocked keeps why and on what it waits, so its blocker still unblocks it.
macro_rules! claim_block {
    ($keep:literal) => {
        concat!(
            "block_reason = CASE WHEN ",
            $keep,
            " THEN block_reason END, ",
            "blocked_at = CASE WHEN ",
            $keep,
            " THEN blocked_at END, ",
            "waiting_kind = CASE WHEN ",
            $keep,
            " THEN waiting_kind END, ",
            "waiting_task_id = CASE WHEN ",
            $keep,
            " THEN waiting_task_id END, ",
            "waiting_text = CASE WHEN ",
            $keep,
            " THEN waiting_text END, ",
            "unblock_text = CASE WHEN ",
            $keep,
            " THEN unblock_text END, ",
            "waiting_until = CASE WHEN ",
            $keep,
            " THEN waiting_until END, ",
            "block_ask = CASE WHEN ",
            $keep,
            " THEN block_ask END, ",
            "block_options = CASE WHEN ",
            $keep,
            " THEN block_options ELSE '[]' END, ",
            "block_question_at = CASE WHEN ",
            $keep,
            " THEN block_question_at END"
        )
    };
}

/// The guarded claim on an already-open write transaction.
async fn claim_locked(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    req: &ClaimRequest,
) -> StoreResult<ClaimAttempt> {
    let c = &req.claimant;
    let id = task.to_string();
    let agent = c.agent.to_string();
    let now = ts::enc(req.now);

    let Some(row) = sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks WHERE scope_id = ?1 AND id = ?2"
    ))
    .bind(in_scope)
    .bind(&id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(ClaimAttempt {
            previous: None,
            eligible: false,
            claimed: None,
            blocked_by: Vec::new(),
            reserved_by: None,
        });
    };
    let previous = task_from(&row)?;
    let extra: Vec<ProjectId> = sqlx::query_scalar::<_, String>(
        "SELECT project_id FROM task_projects WHERE scope_id = ?1 AND task_id = ?2",
    )
    .bind(in_scope)
    .bind(&id)
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(|p| uuid_of(p))
    .collect::<StoreResult<_>>()?;
    if !eligible(&previous, &extra, c)
        || !requirements_met(conn, in_scope, c.agent, &previous.requirements).await?
    {
        return Ok(ClaimAttempt {
            previous: Some(previous),
            eligible: false,
            claimed: None,
            blocked_by: Vec::new(),
            reserved_by: None,
        });
    }

    // A `requires_plan` task is claimed into `planning`, unless its plan was approved before
    // a reopen (then it is claimed straight into `claimed`); a planning task stays planning
    // on a takeover, and a submitted plan (waiting on the human) keeps having no lease.
    // A fleet follow-up takes a blocked, review or delivering task over where it stands
    // (plan §5.2): read once here, under the claim's write lock.
    let keep = matches!(
        previous.status,
        TaskStatus::Blocked | TaskStatus::Review | TaskStatus::Delivering
    ) && super::fleet::holds_live_run_in(conn, in_scope, task, c.token).await?;
    let claimed = sqlx::query(concat!(
        "UPDATE tasks
            SET owner_session_id = ?2, owner_agent_id = ?3,
                status = CASE WHEN status = 'open'
                                   AND (plan_only = 1
                                        OR (requires_plan AND plan_state <> 'approved'))
                                   THEN 'planning'
                              WHEN status = 'planning' THEN 'planning'
                              -- A fleet follow-up takes the task over where it stands.
                              WHEN status IN ('blocked', 'review', 'delivering') AND ?12
                                   THEN status
                              ELSE 'claimed' END,
                plan_state = CASE WHEN status = 'open'
                                       AND (plan_only = 1
                                            OR (requires_plan AND plan_state <> 'approved'))
                                       THEN 'drafting'
                                  ELSE plan_state END,
                lease_expires_at = CASE WHEN status = 'planning' AND plan_state = 'submitted'
                                        THEN NULL
                                        WHEN status IN ('blocked', 'review', 'delivering')
                                             AND ?12
                                        THEN lease_expires_at
                                        ELSE ?4 END,
                lease_epoch = lease_epoch + 1, version = version + 1, updated_at = ?5, ",
        claim_block!("?12"),
        "
          WHERE scope_id = ?1 AND id = ?6 AND ",
        unreserved!("?11"),
        "
            AND (((status = 'open'
                   OR (status IN ('claimed', 'planning') AND lease_expires_at < ?7))
                  AND ",
        claim_gate!(),
        ")
                 OR (status IN ('claimed', 'planning', 'blocked', 'review') AND owner_agent_id = ?8
                     AND (owner_session_id = ?9
                          OR NOT EXISTS (SELECT 1 FROM sessions s
                                          WHERE s.scope_id = ?1 AND s.id = tasks.owner_session_id
                                            AND s.last_heartbeat_at >= ?10)))
                 -- A fleet follow-up (plan §5.2): the holder is the session of an ended run
                 -- of this task, and the claimant holds the task's live run's token.
                 OR (status IN ('claimed', 'planning', 'blocked', 'review', 'delivering')
                     AND EXISTS (SELECT 1 FROM fleet_runs ended
                                  WHERE ended.scope_id = ?1 AND ended.task_id = tasks.id
                                    AND ended.session_id = tasks.owner_session_id
                                    AND ended.status NOT IN
                                        ('queued', 'claimed', 'preparing', 'running'))
                     AND EXISTS (SELECT 1 FROM fleet_runs live
                                  WHERE live.scope_id = ?1 AND live.task_id = tasks.id
                                    AND live.status IN ('claimed', 'preparing', 'running')
                                    AND live.run_token_id = ?11)))
          RETURNING ",
        task_cols!()
    ))
    .bind(in_scope)
    .bind(c.session.to_string())
    .bind(&agent)
    .bind(ts::enc(req.lease_until(&previous)))
    .bind(&now)
    .bind(&id)
    .bind(&now)
    .bind(&agent)
    .bind(c.session.to_string())
    .bind(ts::enc(req.live_since))
    .bind(c.token.to_string())
    .bind(keep)
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()?;

    let mut blocked_by = Vec::new();
    let mut reserved_by = None;
    if let Some(task) = &claimed {
        record_event(
            conn,
            in_scope,
            task,
            &claim_event(&previous, req),
            Some(c.token),
        )
        .await?;
        if task.status == TaskStatus::Claimed {
            enqueue_source_lifecycle_in(conn, in_scope, task, req.now).await?;
        }
    } else {
        blocked_by = unsatisfied_in(conn, in_scope, task).await?;
        reserved_by = super::fleet::reserving_run_in(conn, in_scope, task).await?;
    }
    Ok(ClaimAttempt {
        previous: Some(previous),
        eligible: true,
        claimed,
        blocked_by,
        reserved_by,
    })
}

/// The task `id` as read inside a transaction.
async fn task_in(conn: &mut SqliteConnection, in_scope: &str, id: TaskId) -> StoreResult<Task> {
    let row = sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks WHERE scope_id = ?1 AND id = ?2"
    ))
    .bind(in_scope)
    .bind(id.to_string())
    .fetch_one(&mut *conn)
    .await?;
    task_from(&row)
}

impl SqliteStore {
    pub(super) async fn revise_task_estimate(
        &self,
        req: &ReviseTaskEstimateRequest,
    ) -> StoreResult<Option<Task>> {
        if req.rationale.trim().is_empty() {
            return Ok(None);
        }
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT size FROM tasks WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(req.task.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(previous) = previous else {
            return Ok(None);
        };
        let size = match req.size {
            crate::store::TaskSize::Xs => "XS",
            crate::store::TaskSize::S => "S",
            crate::store::TaskSize::M => "M",
            crate::store::TaskSize::L => "L",
            crate::store::TaskSize::Xl => "XL",
        };
        if previous == size {
            return Ok(None);
        }
        let updated = sqlx::query(concat!("UPDATE tasks SET size = ?3, version = version + 1, updated_at = ?4 WHERE scope_id = ?1 AND id = ?2 AND status NOT IN ('done', 'cancelled') RETURNING ", task_cols!()))
            .bind(in_scope).bind(req.task.to_string()).bind(size).bind(ts::enc(req.event.at))
            .fetch_optional(&mut *tx).await?.as_ref().map(task_from).transpose()?;
        if updated.is_some() {
            let mut event = req.event.clone();
            event.kind = TaskEventKind::EstimateRevised;
            event.note = Some(req.rationale.clone());
            event.payload = Some(
                serde_json::json!({"previous_size": previous, "size": size, "rationale": req.rationale}),
            );
            insert_event(&mut tx, in_scope, &event, req.token).await?;
        }
        tx.commit().await?;
        Ok(updated)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn insert_task(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<Cover>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        blocked_by: &[(TaskId, DependUntil)],
    ) -> StoreResult<TaskInsert> {
        self.insert_task_inner(
            task,
            extra_projects,
            cover,
            token,
            event,
            first_message,
            blocked_by,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn insert_task_with_source(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<Cover>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        blocked_by: &[(TaskId, DependUntil)],
        source_ref: &crate::store::ExternalRefDraft,
    ) -> StoreResult<TaskInsert> {
        self.insert_task_inner(
            task,
            extra_projects,
            cover,
            token,
            event,
            first_message,
            blocked_by,
            Some(source_ref),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_task_inner(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<Cover>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        blocked_by: &[(TaskId, DependUntil)],
        source_ref: Option<&crate::store::ExternalRefDraft>,
    ) -> StoreResult<TaskInsert> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // Project, creator and chain ids resolve through merges here, under the write lock.
        let live = live_task(&mut tx, in_scope, task).await?;
        let task = &live;
        let mut extras = Vec::with_capacity(extra_projects.len());
        for p in extra_projects {
            extras.push(live_project(&mut tx, in_scope, *p).await?);
        }
        let extra_projects = extras.as_slice();
        if matches!(task.created_by, Actor::Agent(_, _))
            && let Some(parent) = task.parent_id
        {
            let limit = nesting_limit_in(&mut tx, in_scope, task.project_id).await?;
            let depth: i64 = sqlx::query_scalar(
                "WITH RECURSIVE up(id, parent_id, depth) AS (
                     SELECT id, parent_id, 0 FROM tasks WHERE scope_id = ?1 AND id = ?2
                     UNION ALL
                     SELECT p.id, p.parent_id, up.depth + 1 FROM tasks p JOIN up ON p.id = up.parent_id
                      WHERE p.scope_id = ?1)
                 SELECT COALESCE(MAX(depth), 0) FROM up",
            )
            .bind(in_scope)
            .bind(parent.to_string())
            .fetch_one(&mut *tx)
            .await?;
            if u32::try_from(depth.saturating_add(1)).unwrap_or(u32::MAX) > limit {
                tx.commit().await?;
                return Ok(TaskInsert::TooDeep);
            }
        }
        let mut sanctioned = task.sanctioned;
        if let Some(parent) = task.parent_id {
            // The parent's status and the covering rule, read under the write lock.
            let row: Option<(String, Option<bool>)> = sqlx::query_as(
                "SELECT CASE WHEN plan_only = 1 AND status = 'open' THEN 'backlog'
                             ELSE status END,
                        sanctioned = 1 AND (requires_plan = 0 OR plan_state = 'approved')
                          AND owner_session_id = ?3
                          AND status IN ('planning', 'claimed', 'blocked', 'review')
                   FROM tasks WHERE scope_id = ?1 AND id = ?2",
            )
            .bind(in_scope)
            .bind(parent.to_string())
            .bind(cover.map(|c| c.session.to_string()))
            .fetch_optional(&mut *tx)
            .await?;
            if row.as_ref().is_some_and(|(status, _)| status == "planning") {
                tx.commit().await?;
                return Ok(TaskInsert::ParentPlanning);
            }
            if task.status != TaskStatus::Backlog
                && row.as_ref().is_some_and(|(status, _)| status == "backlog")
            {
                tx.commit().await?;
                return Ok(TaskInsert::ParentBacklog);
            }
            // The placement, re-decided under the same lock: a running parent that has its own
            // work (or already had a parent put above it) takes the subtask beside it instead.
            let running: Option<i64> = sqlx::query_scalar(concat!(
                "SELECT 1 FROM tasks t
                  WHERE t.scope_id = ?1 AND t.id = ?2 AND t.status IN ('claimed', 'blocked')
                    AND (EXISTS (SELECT 1 FROM task_events e
                                  WHERE e.scope_id = ?1 AND e.task_id = t.id
                                    AND e.kind = 'moved_under_new_parent')
                         OR (",
                parent_above_rule!(),
                "))"
            ))
            .bind(in_scope)
            .bind(parent.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if running.is_some() {
                tx.commit().await?;
                return Ok(TaskInsert::ParentRunning);
            }
            // The subtask's project, checked against the parent as it is now: its own or one
            // it spans (both resolved through merges, under the write lock).
            let in_project: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM tasks t
                  WHERE t.scope_id = ?1 AND t.id = ?2
                    AND (t.project_id = ?3
                         OR EXISTS (SELECT 1 FROM task_projects p
                                     WHERE p.scope_id = ?1 AND p.task_id = t.id
                                       AND p.project_id = ?3))",
            )
            .bind(in_scope)
            .bind(parent.to_string())
            .bind(task.project_id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if in_project.is_none() {
                tx.commit().await?;
                return Ok(TaskInsert::ProjectMismatch);
            }
            if cover.is_some() {
                sanctioned &= row.and_then(|(_, covered)| covered).unwrap_or(false);
            }
        } else if cover.is_some() {
            sanctioned = false;
        }
        // A child whose cover dropped under the lock needs the plan gate it would have had
        // without one.
        let requires_plan = match cover {
            Some(c) if !sanctioned => c.uncovered_requires_plan,
            _ => task.requires_plan,
        };
        let task = Task {
            sanctioned,
            requires_plan,
            ..task.clone()
        };
        write_task_rows(
            &mut tx,
            in_scope,
            &task,
            extra_projects,
            token,
            event,
            first_message,
        )
        .await?;
        insert_blocked_by(&mut tx, in_scope, task.id, blocked_by, event.at).await?;
        if let Some(r) = source_ref {
            // SQLite has one writer, so this count and the insert below cannot race.
            if let Some(cap) = r.cap {
                let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_refs WHERE scope_id = ?1 AND source = ?2 AND project_id = ?3 AND created_at >= ?4")
                    .bind(in_scope).bind(&r.source).bind(task.project_id.to_string()).bind(ts::enc(cap.since))
                    .fetch_one(&mut *tx).await?;
                if n >= i64::from(cap.max) {
                    tx.rollback().await?;
                    return Ok(TaskInsert::SourceCapped);
                }
            }
            let inserted = sqlx::query("INSERT OR IGNORE INTO external_refs (scope_id,source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)")
                .bind(in_scope).bind(&r.source).bind(&r.host).bind(&r.external_id).bind(task.id.to_string())
                .bind(task.project_id.to_string()).bind(&r.canonical_url).bind(&r.metadata_json).bind(ts::enc(r.created_at))
                .execute(&mut *tx).await?.rows_affected();
            if inserted == 0 {
                let existing: String = sqlx::query_scalar("SELECT task_id FROM external_refs WHERE scope_id = ?1 AND source=?2 AND host=?3 AND external_id=?4")
                    .bind(in_scope).bind(&r.source).bind(&r.host).bind(&r.external_id).fetch_one(&mut *tx).await?;
                let existing = uuid_of::<TaskId>(&existing)?;
                tx.rollback().await?;
                return Ok(TaskInsert::ExistingSource(existing));
            }
            if let Some(job) = r.standing_job_id {
                sqlx::query(
                    "UPDATE tasks SET standing_job_id = ?3 WHERE scope_id = ?1 AND id = ?2",
                )
                .bind(in_scope)
                .bind(task.id.to_string())
                .bind(job.to_string())
                .execute(&mut *tx)
                .await?;
            }
            if r.source == "github" {
                let payload = serde_json::json!({"task_id": task.id, "task_title": task.title, "url": r.canonical_url, "metadata": serde_json::from_str::<serde_json::Value>(&r.metadata_json).unwrap_or_default()}).to_string();
                let (id, effect_key, at) = (
                    uuid::Uuid::new_v4().to_string(),
                    format!("task:{}:accepted", task.id),
                    ts::enc(event.at),
                );
                let n = sqlx::query("INSERT OR IGNORE INTO task_source_effects (scope_id,id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES (?1,?2,'github',?3,?4,?5,'comment_accepted',?6,?7,?7)")
                    .bind(in_scope).bind(&id).bind(&r.host).bind(&r.external_id)
                    .bind(&effect_key).bind(payload).bind(&at)
                    .execute(&mut *tx).await?.rows_affected();
                if n == 1 {
                    super::task_sources::enqueue_task_source_queue(
                        &mut tx,
                        in_scope,
                        &id,
                        "comment_accepted",
                        &effect_key,
                        &at,
                        &at,
                    )
                    .await?;
                }
            }
        }
        tx.commit().await?;
        Ok(TaskInsert::Inserted { sanctioned })
    }

    pub(super) async fn insert_parent_above(
        &self,
        req: &InsertParentRequest<'_>,
    ) -> StoreResult<Option<ParentInserted>> {
        let in_scope = self.db.scope();
        let id = req.task.to_string();
        let mut tx = self.db.write().await?;
        // The guard, as a read under the write lock.
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks t
              WHERE t.scope_id = ?1 AND t.id = ?2 AND t.parent_id IS ?3
                AND t.status IN ('claimed', 'blocked')
                AND ",
            parent_above_rule!()
        ))
        .bind(in_scope)
        .bind(&id)
        .bind(req.previous_parent.map(|p| p.to_string()))
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        let Some(running) = guarded else {
            tx.commit().await?;
            return Ok(None);
        };
        if matches!(req.child.created_by, Actor::Agent(_, _)) {
            let limit = nesting_limit_in(&mut tx, in_scope, req.child.project_id).await?;
            let depth: i64 = sqlx::query_scalar(
                "WITH RECURSIVE up(id, parent_id, depth) AS (
                     SELECT id, parent_id, 0 FROM tasks WHERE scope_id = ?1 AND id = ?2
                     UNION ALL
                     SELECT p.id, p.parent_id, up.depth + 1 FROM tasks p JOIN up ON p.id = up.parent_id
                      WHERE p.scope_id = ?1)
                 SELECT COALESCE(MAX(depth), 0) FROM up",
            )
            .bind(in_scope)
            .bind(running.id.to_string())
            .fetch_one(&mut *tx)
            .await?;
            if u32::try_from(depth.saturating_add(1)).unwrap_or(u32::MAX) > limit {
                tx.commit().await?;
                return Ok(None);
            }
        }
        // The new parent is held by the running task's holder, as read here; project, creator
        // and chain ids resolve through merges, under the write lock.
        let (parent, child, claimed) = parent_above_rows(req, &running);
        let parent = live_task(&mut tx, in_scope, &parent).await?;
        let child = live_task(&mut tx, in_scope, &child).await?;
        insert_task_row(&mut tx, in_scope, &parent, req.token).await?;
        // Axle made this parent: it finishes on its own when its last child closes.
        sqlx::query("UPDATE tasks SET auto_parent = 1 WHERE scope_id = ?1 AND id = ?2")
            .bind(in_scope)
            .bind(parent.id.to_string())
            .execute(&mut *tx)
            .await?;
        // The running task's participating projects move up to the new parent (a subtask
        // belongs to one project); the new subtask is in one of them or the parent's own.
        sqlx::query(
            "INSERT INTO task_projects (scope_id, task_id, project_id)
             SELECT scope_id, ?2,
                 project_id FROM task_projects WHERE scope_id = ?1 AND task_id = ?3
                   AND project_id <> ?4
             ON CONFLICT DO NOTHING",
        )
        .bind(in_scope)
        .bind(parent.id.to_string())
        .bind(&id)
        .bind(parent.project_id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM task_projects WHERE scope_id = ?1 AND task_id = ?2")
            .bind(in_scope)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE tasks SET parent_id = ?2, version = version + 1, updated_at = ?3
             WHERE scope_id = ?1 AND id = ?4",
        )
        .bind(in_scope)
        .bind(parent.id.to_string())
        .bind(ts::enc(req.moved_event.at))
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        insert_task_row(&mut tx, in_scope, &child, req.token).await?;
        insert_blocked_by(
            &mut tx,
            in_scope,
            child.id,
            req.child_blocked_by,
            req.child_event.at,
        )
        .await?;
        insert_event(&mut tx, in_scope, req.parent_event, req.token).await?;
        insert_message(&mut tx, in_scope, req.parent_first, req.token).await?;
        insert_event(&mut tx, in_scope, &claimed, req.token).await?;
        insert_event(&mut tx, in_scope, req.moved_event, req.token).await?;
        // The running task's old parent is now its grandparent: relink its merges.
        super::delivery_merges::relink_tasks(&mut tx, in_scope, &[req.task]).await?;
        insert_event(&mut tx, in_scope, req.child_event, req.token).await?;
        insert_message(&mut tx, in_scope, req.child_first, req.token).await?;
        let note = insert_message(&mut tx, in_scope, req.note, req.token).await?;
        let inserted = ParentInserted {
            parent: task_in(&mut tx, in_scope, parent.id).await?,
            moved: task_in(&mut tx, in_scope, req.task).await?,
            child: task_in(&mut tx, in_scope, child.id).await?,
            note,
        };
        tx.commit().await?;
        Ok(Some(inserted))
    }

    pub(super) async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>> {
        let in_scope = self.db.scope();
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.to_string()), Some(s.to_string())),
            None => (None, None),
        };
        let id = req.task.to_string();
        let mut tx = self.db.write().await?;
        // The guard, as a read under the write lock (a no-op addition writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE scope_id = ?1 AND id = ?2 AND parent_id IS NULL AND status <> 'cancelled'
               AND (status <> 'done' OR ?5)
               AND (?3 IS NULL OR created_by_agent_id = ?3
                    OR (owner_session_id = ?4
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))"
        ))
        .bind(in_scope)
        .bind(&id)
        .bind(&agent)
        .bind(&session)
        .bind(req.allow_done)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        let Some(mut task) = guarded else {
            tx.commit().await?;
            return Ok(None);
        };
        let mut added = Vec::new();
        let mut names = Vec::new();
        let mut live = Vec::with_capacity(req.projects.len());
        for p in req.projects {
            live.push(live_project(&mut tx, in_scope, *p).await?);
        }
        for project in &live {
            if *project == task.project_id || added.contains(project) {
                continue;
            }
            let inserted = sqlx::query(
                "INSERT INTO task_projects (scope_id, task_id, project_id) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(project.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if inserted {
                added.push(*project);
                let name: String = sqlx::query_scalar(
                    "SELECT display_name FROM projects WHERE scope_id = ?1 AND id = ?2",
                )
                .bind(in_scope)
                .bind(project.to_string())
                .fetch_one(&mut *tx)
                .await?;
                names.push(name);
            }
        }
        if !added.is_empty() {
            task = sqlx::query(concat!(
                "UPDATE tasks SET version = version + 1, updated_at = ?2 WHERE scope_id = ?1
                 AND id = ?3 RETURNING ",
                task_cols!()
            ))
            .bind(in_scope)
            .bind(ts::enc(req.event.at))
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(StoreError::from)
            .and_then(|row| task_from(&row))?;
            let mut event = req.event.clone();
            event.payload = Some(projects_added_payload(&added));
            insert_event(&mut tx, in_scope, &event, req.token).await?;
            let mut note = req.note.clone();
            note.body = projects_added_note(&names);
            insert_message(&mut tx, in_scope, &note, req.token).await?;
        }
        tx.commit().await?;
        Ok(Some(ProjectsAdded { task, added }))
    }

    pub(super) async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved> {
        let in_scope = self.db.scope();
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.to_string()), Some(s.to_string())),
            None => (None, None),
        };
        let id = req.task.to_string();
        let parent = req.parent.to_string();
        let mut tx = self.db.write().await?;
        // The whole guard as one read under the write lock; the ancestor walk rules out
        // cycles (the task is top-level, so it can only be the parent or an ancestor of it).
        let allowed: Option<i64> = sqlx::query(
            "WITH RECURSIVE ancestors(id, parent_id) AS (
                 SELECT id, parent_id FROM tasks WHERE scope_id = ?1 AND id = ?5
                 UNION
                 SELECT t.id, t.parent_id FROM tasks t JOIN ancestors a ON t.id = a.parent_id
                   WHERE t.scope_id = ?1
             )
             SELECT 1 AS ok FROM tasks t, tasks p
             WHERE t.scope_id = ?1 AND t.id = ?2 AND p.id = ?5 AND t.parent_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM task_projects x WHERE x.scope_id = ?1
                 AND x.task_id = t.id)
               AND (?3 IS NULL OR t.created_by_agent_id = ?3
                    OR (t.owner_session_id = ?4
                        AND t.status IN ('planning', 'claimed', 'blocked', 'review')))
               AND p.status NOT IN ('planning', 'done', 'cancelled')
               AND ((p.status <> 'backlog' AND NOT (p.plan_only = 1 AND p.status = 'open'))
                    OR t.status = 'backlog')
               AND (p.project_id = t.project_id
                    OR EXISTS (SELECT 1 FROM task_projects x
                               WHERE x.scope_id = ?1 AND x.task_id = p.id
                                 AND x.project_id = t.project_id))
               AND NOT EXISTS (SELECT 1 FROM ancestors a WHERE a.id = t.id)",
        )
        .bind(in_scope)
        .bind(&id)
        .bind(&agent)
        .bind(&session)
        .bind(&parent)
        .fetch_optional(&mut *tx)
        .await?
        .map(|row| row.try_get("ok"))
        .transpose()?;
        if allowed.is_none() {
            tx.commit().await?;
            return Ok(Moved::Refused);
        }
        // The new ancestors of the moved subtree are the parent and its ancestors: no task in
        // the subtree may be waiting on one of them.
        let waiting: Option<String> = sqlx::query_scalar(
            "WITH RECURSIVE
                 up(id, parent_id) AS (
                     SELECT id, parent_id FROM tasks WHERE scope_id = ?1 AND id = ?3
                     UNION
                     SELECT t.id, t.parent_id FROM tasks t JOIN up ON t.id = up.parent_id
                       WHERE t.scope_id = ?1),
                 down(id) AS (
                     SELECT id FROM tasks WHERE scope_id = ?1 AND id = ?2
                     UNION
                     SELECT t.id FROM tasks t JOIN down ON t.parent_id = down.id
                       WHERE t.scope_id = ?1)
             SELECT CAST(w.id AS TEXT) FROM down d JOIN tasks w ON w.scope_id = ?1 AND w.id = d.id
              WHERE w.status = 'blocked' AND w.waiting_kind = 'task'
                AND w.waiting_task_id IN (SELECT id FROM up)
              ORDER BY w.created_at, w.id LIMIT 1",
        )
        .bind(in_scope)
        .bind(req.task.to_string())
        .bind(&parent)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(w) = waiting {
            tx.commit().await?;
            let w: uuid::Uuid = w
                .parse()
                .map_err(|e| StoreError::Corrupt(format!("task id {w:?}: {e}")))?;
            return Ok(Moved::WaitOnAncestor(w.into()));
        }
        let task = sqlx::query(concat!(
            "UPDATE tasks SET parent_id = ?2, version = version + 1, updated_at = ?3
             WHERE scope_id = ?1 AND id = ?4
             RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(&parent)
        .bind(ts::enc(req.event.at))
        .bind(&id)
        .fetch_one(&mut *tx)
        .await
        .map_err(StoreError::from)
        .and_then(|row| task_from(&row))?;
        insert_event(&mut tx, in_scope, &req.event, req.token).await?;
        // A new parent moves the fix-forwards the task's merges link.
        super::delivery_merges::relink_tasks(&mut tx, in_scope, &[req.task]).await?;
        tx.commit().await?;
        Ok(Moved::Moved(task))
    }

    pub(super) async fn get_tasks(&self, ids: &[TaskId]) -> StoreResult<Vec<Task>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE scope_id = ?1 AND id IN (SELECT value FROM json_each(?2))"
        ))
        .bind(self.db.scope())
        .bind(serde_json::to_string(&ids).expect("strings serialize"))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    pub(super) async fn duplicate_candidates(
        &self,
        project: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<DuplicateCandidate>> {
        let rows = sqlx::query(
            "SELECT id, title, status, parent_id FROM (
               SELECT id, title, status, parent_id, ROW_NUMBER() OVER (
                   PARTITION BY status ORDER BY created_at DESC, id DESC) AS n
                 FROM tasks
                WHERE scope_id = ?1 AND project_id = ?2 AND status NOT IN ('done', 'cancelled'))
              WHERE n <= ?3
             UNION ALL
             SELECT * FROM (
               SELECT id, title, status, parent_id FROM tasks
                WHERE scope_id = ?1 AND project_id = ?2 AND status = 'done' AND done_at >= ?4
                ORDER BY done_at DESC, id DESC LIMIT ?5)",
        )
        .bind(self.db.scope())
        .bind(project.to_string())
        .bind(DUPLICATE_LIVE_PER_STATUS)
        .bind(ts::enc(now - DUPLICATE_DONE_WINDOW))
        .bind(DUPLICATE_DONE_CAP)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(DuplicateCandidate {
                    id: uuid_of(row.try_get("id")?)?,
                    title: row.try_get("title")?,
                    status: parse_text(row.try_get("status")?)?,
                    parent_id: opt_uuid(row, "parent_id")?,
                })
            })
            .collect()
    }

    pub(super) async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE scope_id = ?1 AND id = ?2"
        ))
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()
    }

    pub(super) async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>> {
        let in_scope = self.db.scope();
        sqlx::query_scalar::<_, String>(
            "SELECT project_id FROM task_projects WHERE scope_id = ?1 AND task_id = ?2 ORDER BY
             project_id",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|p| uuid_of(p))
        .collect()
    }

    pub(super) async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        let (mode, cutoffs) = filter.done_parts(ts::enc);
        let sql = list_tasks_sql(filter);
        sqlx::query(sql)
            .bind(self.db.scope())
            .bind(filter.project.map(|p| p.to_string()))
            .bind(filter.status.map(|s| s.as_str()))
            .bind(filter.owner.map(|a| a.to_string()))
            .bind(filter.parent.map(|p| p.to_string()))
            .bind(filter.top_level)
            .bind(mode)
            .bind(cutoffs)
            .bind(filter.title.as_deref().map(like_pattern))
            .bind(filter.priority.map(|p| p.as_str()))
            .bind(filter.min_priority.map(|p| p.rank()))
            .bind(filter.hide_backlog)
            .bind(filter.plan_only)
            .bind(filter.after.map(|t| t.to_string()))
            .bind(filter.limit.map_or(-1, i64::from))
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(task_from)
            .collect()
    }

    pub(super) async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        let (mode, cutoffs) = filter.done_parts(ts::enc);
        let sql = count_tasks_sql(filter);
        let n: i64 = sqlx::query_scalar(sql)
            .bind(self.db.scope())
            .bind(filter.project.map(|p| p.to_string()))
            .bind(filter.status.map(|s| s.as_str()))
            .bind(filter.owner.map(|a| a.to_string()))
            .bind(filter.parent.map(|p| p.to_string()))
            .bind(filter.top_level)
            .bind(mode)
            .bind(cutoffs)
            .bind(filter.title.as_deref().map(like_pattern))
            .bind(filter.priority.map(|p| p.as_str()))
            .bind(filter.min_priority.map(|p| p.rank()))
            .bind(filter.hide_backlog)
            .bind(filter.plan_only)
            .fetch_one(&mut *self.db.read().await?)
            .await?;
        Ok(n as u64)
    }

    pub(super) async fn append_task_event(&self, event: &TaskEvent) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        insert_event(&mut tx, in_scope, event, None).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>> {
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note, payload, created_at
             FROM task_events WHERE scope_id = ?1 AND task_id = ?2 ORDER BY created_at, id",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    pub(super) async fn task_events_page(
        &self,
        id: TaskId,
        kind: Option<TaskEventKind>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>> {
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note, payload, created_at
             FROM task_events
             WHERE scope_id = ?1 AND task_id = ?2 AND (?3 IS NULL OR kind = ?3)
               AND (?4 IS NULL
                    OR (created_at, id) < (SELECT b.created_at, b.id FROM task_events b
                                           WHERE b.scope_id = ?1 AND b.id = ?4))
             ORDER BY created_at DESC, id DESC LIMIT ?5",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(kind.map(|k| k.as_str()))
        .bind(before.map(|b| b.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    pub(super) async fn human_event_devices(
        &self,
        id: TaskId,
    ) -> StoreResult<Vec<(uuid::Uuid, String)>> {
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT e.id, t.label
               FROM task_events e
               JOIN tokens t /* unscoped: server-level */ ON t.id = e.token_id
              WHERE e.scope_id = ?1 AND e.task_id = ?2 AND e.actor_agent_id IS NULL
                AND t.kind = 'operator'",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| Ok((uuid_of(r.try_get("id")?)?, r.try_get("label")?)))
        .collect()
    }

    pub(super) async fn task_events_activity_page(
        &self,
        project: Option<ProjectId>,
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::TaskEventActivity>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT e.id, e.task_id, e.kind, e.actor_agent_id, e.actor_session_id, e.note,
                    e.payload, e.created_at, t.title AS task_title,
                    t.project_id AS event_project_id
               FROM task_events e JOIN tasks t
                 ON t.scope_id = ?1 AND t.scope_id = e.scope_id AND t.id = e.task_id
              WHERE e.scope_id = ?1
                AND (?2 IS NULL OR t.project_id = ?2 OR EXISTS (
                    SELECT 1 FROM task_projects tp
                     WHERE tp.scope_id = ?1 AND tp.scope_id = e.scope_id AND tp.task_id = t.id
                       AND tp.project_id = ?2))
                AND (?3 IS NULL OR (e.created_at, e.id) < (
                    SELECT b.created_at, b.id FROM task_events b
                     WHERE b.scope_id = ?1 AND b.scope_id = e.scope_id AND b.id = ?3))
              ORDER BY e.created_at DESC, e.id DESC LIMIT ?4",
        )
        .bind(in_scope)
        .bind(project.map(|id| id.to_string()))
        .bind(before.map(|id| id.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(crate::store::TaskEventActivity {
                    event: event_from(row)?,
                    task_title: row.try_get("task_title")?,
                    project_id: uuid_of::<ProjectId>(row.try_get("event_project_id")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn latest_task_events(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        let in_scope = self.db.scope();
        // Driven from the listed ids, each through `task_events_page`'s order.
        sqlx::query(
            "SELECT e.id, e.task_id, e.kind, e.actor_agent_id, e.actor_session_id, e.note,
                    e.payload, e.created_at
               FROM (SELECT DISTINCT value AS listed_id FROM json_each(?2)) j
               CROSS JOIN task_events e
              WHERE e.scope_id = ?1 AND e.task_id = j.listed_id AND e.kind = ?3
                AND e.id = (SELECT b.id FROM task_events b
                             WHERE b.scope_id = ?1 AND b.task_id = j.listed_id AND b.kind = ?3
                             ORDER BY b.created_at DESC, b.id DESC LIMIT 1)",
        )
        .bind(in_scope)
        .bind(listed(ids))
        .bind(kind.as_str())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    pub(super) async fn latest_check(
        &self,
        task: TaskId,
        head: &str,
    ) -> StoreResult<Option<TaskEvent>> {
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note, payload, created_at
               FROM task_events
              WHERE scope_id = ?1 AND task_id = ?2 AND kind = 'checked'
                AND json_extract(payload, '$.head') = ?3
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(self.db.scope())
        .bind(task.to_string())
        .bind(head)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(event_from)
        .transpose()
    }

    pub(super) async fn task_events_of_kind(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note, payload, created_at
               FROM task_events
              WHERE scope_id = ?1 AND kind = ?3
                AND task_id IN (SELECT value FROM json_each(?2))
              ORDER BY created_at, id",
        )
        .bind(self.db.scope())
        .bind(listed(ids))
        .bind(kind.as_str())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    pub(super) async fn children_of(&self, parents: &[TaskId]) -> StoreResult<Vec<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE scope_id = ?1
                AND parent_id IN (SELECT value FROM json_each(?2))
              ORDER BY created_at, id"
        ))
        .bind(self.db.scope())
        .bind(listed(parents))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    pub(super) async fn task_activity(&self, ids: &[TaskId]) -> StoreResult<Vec<TaskActivity>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT t.id AS task_id,
                    (SELECT s.last_tool_call_at FROM sessions s
                      WHERE s.scope_id = ?1 AND s.id = t.owner_session_id) AS tool_at,
                    (SELECT MAX(s.last_tool_call_at) FROM sessions s
                      WHERE s.scope_id = ?1 AND s.agent_id = t.owner_agent_id) AS agent_tool_at,
                    (SELECT e.created_at FROM task_events e
                      WHERE e.scope_id = ?1 AND e.task_id = t.id
                        AND e.kind NOT IN ('needs_you_hidden', 'needs_you_restored')
                      ORDER BY e.created_at DESC, e.id DESC LIMIT 1) AS event_at,
                    (SELECT m.created_at FROM messages m
                      WHERE m.scope_id = ?1 AND m.task_id = t.id
                      ORDER BY m.seq DESC LIMIT 1) AS post_at
               FROM (SELECT DISTINCT value AS listed_id FROM json_each(?2)) j
               CROSS JOIN tasks t
              WHERE t.scope_id = ?1 AND t.id = j.listed_id",
        )
        .bind(in_scope)
        .bind(listed(ids))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(TaskActivity {
                    task_id: uuid_of(row.try_get("task_id")?)?,
                    owner_tool_call_at: opt_ts(row, "tool_at")?,
                    agent_tool_call_at: opt_ts(row, "agent_tool_at")?,
                    last_event_at: opt_ts(row, "event_at")?,
                    last_post_at: opt_ts(row, "post_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn claim_task(
        &self,
        task: TaskId,
        req: &ClaimRequest,
    ) -> StoreResult<ClaimAttempt> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let req = &live_claim(&mut tx, in_scope, req).await?;
        let attempt = claim_locked(&mut tx, in_scope, task, req).await?;
        tx.commit().await?;
        Ok(attempt)
    }

    pub(super) async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>> {
        let in_scope = self.db.scope();
        // The write lock taken by BEGIN IMMEDIATE is SQLite's equivalent of SKIP LOCKED:
        // no other writer can pick the same row between this SELECT and the UPDATE.
        let mut tx = self.db.write().await?;
        let req = &live_claim(&mut tx, in_scope, req).await?;
        let project = live_project(&mut tx, in_scope, project).await?;
        let c = &req.claimant;
        let home = c.project.map(|p| p.to_string());
        // Same reclaimable set as the claim guard minus same-agent takeover: open work and
        // abandoned (expired) claims. `claim_locked` then applies the full guard.
        let picked: Option<String> = sqlx::query_scalar(concat!(
            "SELECT id FROM tasks WHERE scope_id = ?1 AND ",
            claimable!("?8", "?9"),
            " ORDER BY ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id LIMIT 1"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .bind(ts::enc(req.now))
        .bind(&c.harness)
        .bind(&c.host)
        .bind(&home)
        .bind(&home)
        .bind(c.agent.to_string())
        .bind(c.token.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let claimed = match picked {
            Some(id) => {
                claim_locked(&mut tx, in_scope, uuid_of(&id)?, req)
                    .await?
                    .claimed
            }
            None => None,
        };
        tx.commit().await?;
        Ok(claimed)
    }

    pub(super) async fn unsatisfied_blockers(&self, task: TaskId) -> StoreResult<Vec<Blocker>> {
        let in_scope = self.db.scope();
        let mut conn = self.db.read().await?;
        unsatisfied_in(&mut conn, in_scope, task).await
    }

    pub(super) async fn unsatisfied_blockers_of(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, Blocker)>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let in_scope = self.db.scope();
        let listed =
            serde_json::to_string(&tasks.iter().map(|i| i.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        // The same rule as `UNSATISFIED_SQL` (`blockers_clear!`), for many blocked tasks.
        // `CROSS JOIN` keeps the links as the outer loop (found by `task_id` through the
        // primary key); left to itself SQLite walked every task in scope and probed the links
        // for each, about 30 ms per board render on a 6,000-task database.
        sqlx::query(concat!(
            "SELECT bl.task_id AS blocked, bt.id, bt.title FROM task_links bl
               CROSS JOIN tasks bt ON bt.scope_id = ?1 AND bt.id = bl.target_id
              WHERE bl.scope_id = ?1 AND bl.kind = 'blocked-by'
                AND bl.task_id IN (SELECT value FROM json_each(?2)) AND NOT ",
            link_satisfied!("bl.until_stage"),
            " ORDER BY bl.task_id, bt.created_at, bt.id"
        ))
        .bind(in_scope)
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok((
                uuid_of(&row.try_get::<String, _>("blocked")?)?,
                Blocker {
                    id: uuid_of(&row.try_get::<String, _>("id")?)?,
                    title: row.try_get("title")?,
                },
            ))
        })
        .collect()
    }

    pub(super) async fn claimable_tasks(
        &self,
        project: ProjectId,
        claimant: &Claimant,
        now: OffsetDateTime,
        limit: u32,
    ) -> StoreResult<Claimable> {
        let in_scope = self.db.scope();
        let mut conn = self.db.read().await?;
        let project = live_project(&mut conn, in_scope, project).await?;
        let home = match claimant.project {
            Some(p) => Some(live_project(&mut conn, in_scope, p).await?.to_string()),
            None => None,
        };
        // One statement, so the total and the page agree.
        let rows = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            ", COUNT(*) OVER () AS claimable_total FROM tasks WHERE scope_id = ?1 AND ",
            claimable!("?9", "?10"),
            " ORDER BY ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id LIMIT ?8"
        ))
        .bind(in_scope)
        .bind(project.to_string())
        .bind(ts::enc(now))
        .bind(&claimant.harness)
        .bind(&claimant.host)
        .bind(&home)
        .bind(&home)
        .bind(i64::from(limit))
        .bind(claimant.agent.to_string())
        .bind(claimant.token.to_string())
        .fetch_all(&mut *conn)
        .await?;
        let total = match rows.first() {
            Some(r) => u64::try_from(r.try_get::<i64, _>("claimable_total")?).unwrap_or(0),
            None => 0,
        };
        Ok(Claimable {
            tasks: rows.iter().map(task_from).collect::<StoreResult<_>>()?,
            total,
        })
    }

    pub(super) async fn start_backlog(&self, req: &StartRequest) -> StoreResult<Vec<Task>> {
        self.start_backlog_inner(req, None).await
    }

    pub(super) async fn start_backlog_and_assign(
        &self,
        req: &StartRequest,
        assignment: &crate::store::BacklogDispatchAssignment,
    ) -> StoreResult<Vec<Task>> {
        self.start_backlog_inner(req, Some(assignment)).await
    }

    async fn start_backlog_inner(
        &self,
        req: &StartRequest,
        assignment: Option<&crate::store::BacklogDispatchAssignment>,
    ) -> StoreResult<Vec<Task>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // Not under a task being planned only: its approval returns it to the backlog, which
        // a started child would block.
        let planned: bool = sqlx::query_scalar(
            "WITH RECURSIVE up(id) AS (
                 SELECT parent_id FROM tasks
                  WHERE scope_id = ?1 AND id = ?2 AND parent_id IS NOT NULL
                 UNION
                 SELECT t.parent_id FROM tasks t JOIN up ON t.id = up.id
                  WHERE t.scope_id = ?1 AND t.parent_id IS NOT NULL)
             SELECT EXISTS (SELECT 1 FROM tasks
                             WHERE scope_id = ?1 AND id IN (SELECT id FROM up)
                               AND plan_only = 1 AND status IN ('open', 'planning'))",
        )
        .bind(in_scope)
        .bind(req.task.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if planned {
            if assignment.is_some() {
                return Err(StoreError::Conflict(
                    "backlog task is not dispatchable".into(),
                ));
            }
            return Ok(Vec::new());
        }
        let now = ts::enc(req.now);
        // The subtree, the task included: a leaf is sanctioned, a task with children of its
        // own is a container at every level (the wake queue never takes it).
        let mut moved: Vec<Task> = sqlx::query(concat!(
            // A task being planned only (the root too) is not descended into: its subtree
            // stays parked until its plan is decided.
            "WITH RECURSIVE sub(id, planned) AS (
                 SELECT id, plan_only = 1 AND status IN ('open', 'planning')
                   FROM tasks WHERE scope_id = ?1 AND id = ?2
                 UNION
                 SELECT t.id, t.plan_only = 1 AND t.status IN ('open', 'planning')
                   FROM tasks t JOIN sub ON t.parent_id = sub.id
                  WHERE t.scope_id = ?1 AND NOT sub.planned)
             UPDATE tasks
                SET status = 'open', plan_only = 0,
                    sanctioned = CASE WHEN EXISTS (SELECT 1 FROM tasks c
                                                    WHERE c.scope_id = ?1
                                                      AND c.parent_id = tasks.id
                                                      AND c.status NOT IN ('done', 'cancelled'))
                                      THEN 0 ELSE 1 END,
                    version = version + 1, updated_at = ?3
              WHERE scope_id = ?1 AND status = 'backlog' AND id IN (SELECT id FROM sub)
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(req.task.to_string())
        .bind(&now)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(task_from)
        .collect::<StoreResult<_>>()?;
        if moved.is_empty() {
            if assignment.is_some() {
                return Err(StoreError::Conflict(
                    "backlog task is not dispatchable".into(),
                ));
            }
            return Ok(moved);
        }
        // Ancestors still in the backlog become open containers.
        let ancestors: Vec<Task> = sqlx::query(concat!(
            "WITH RECURSIVE up(id) AS (
                 SELECT parent_id FROM tasks
                  WHERE scope_id = ?1 AND id = ?2 AND parent_id IS NOT NULL
                 UNION
                 SELECT t.parent_id FROM tasks t JOIN up ON t.id = up.id
                  WHERE t.scope_id = ?1 AND t.parent_id IS NOT NULL)
             UPDATE tasks
                SET status = 'open', plan_only = 0, sanctioned = 0,
                    version = version + 1, updated_at = ?3
              WHERE scope_id = ?1 AND status = 'backlog' AND id IN (SELECT id FROM up)
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(req.task.to_string())
        .bind(&now)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(task_from)
        .collect::<StoreResult<_>>()?;
        moved.extend(ancestors);
        for task in &moved {
            let mut event = req.event.clone();
            event.id = uuid::Uuid::now_v7();
            event.task_id = task.id;
            event.payload = Some(started_payload(task.id, req.task, !task.sanctioned));
            insert_event(&mut tx, in_scope, &event, None).await?;
        }
        if let Some(assignment) = assignment {
            let (token, request_id) = match assignment {
                crate::store::BacklogDispatchAssignment::Session {
                    token, request_id, ..
                }
                | crate::store::BacklogDispatchAssignment::Fleet {
                    token, request_id, ..
                } => (*token, *request_id),
            };
            match assignment {
                crate::store::BacklogDispatchAssignment::Session {
                    session,
                    at,
                    live_since,
                    idle_before,
                    ..
                } => {
                    let eligible: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM sessions s JOIN agents a
                            ON a.scope_id = ?1 AND a.id=s.agent_id
                            JOIN tasks t ON t.scope_id = ?1 AND t.id=?3
                           WHERE s.scope_id = ?1 AND s.id=?2 AND a.merged_into IS NULL
                             AND s.last_heartbeat_at>=?4 AND s.turn_state='idle'
                             AND s.turn_state_at<=?5 AND s.wake_channel<>'none'
                             AND (s.wake_until IS NULL OR s.wake_until<=?6)
                             AND (a.project_id=t.project_id OR EXISTS (SELECT 1 FROM task_projects p
                               WHERE p.scope_id = ?1 AND p.task_id=t.id AND p.project_id=a.project_id))
                             AND (t.eligible_host IS NULL OR t.eligible_host=a.host)
                             AND (t.eligible_harness IS NULL OR t.eligible_harness=a.harness))",
                    )
                    .bind(in_scope)
                    .bind(session.to_string())
                    .bind(req.task.to_string())
                    .bind(ts::enc(*live_since))
                    .bind(ts::enc(*idle_before))
                    .bind(ts::enc(*at))
                    .fetch_one(&mut *tx)
                    .await?;
                    if !eligible {
                        return Err(StoreError::Conflict(
                            "dispatch target is no longer eligible".into(),
                        ));
                    }
                    let effect_id = uuid::Uuid::now_v7().to_string();
                    let key = format!("session:{session}:task:{}", req.task);
                    sqlx::query(
                        "INSERT INTO pending_wakes
                           (scope_id,session_id,task_id,trigger,from_agent_id,at,effect_id)
                         VALUES (?1,?2,?3,'new_task',NULL,?4,?5)
                         ON CONFLICT DO UPDATE SET
                           trigger=excluded.trigger,from_agent_id=NULL,at=excluded.at",
                    )
                    .bind(in_scope)
                    .bind(session.to_string())
                    .bind(req.task.to_string())
                    .bind(ts::enc(*at))
                    .bind(&effect_id)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "INSERT INTO effects_queue
                           (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,
                            next_attempt_at,created_at,updated_at)
                         VALUES (?1,?2,'pending_wake',?3,?4,'pending',0,8,?5,?5,?5)
                         ON CONFLICT(scope_id,kind,effect_key) DO UPDATE SET
                           state=CASE WHEN effects_queue.state='leased' THEN 'leased' ELSE 'pending' END,
                           attempts=CASE WHEN effects_queue.state='leased' THEN effects_queue.attempts ELSE 0 END,
                           next_attempt_at=CASE WHEN effects_queue.state='leased'
                                                THEN effects_queue.next_attempt_at ELSE excluded.next_attempt_at END,
                           lease_token=CASE WHEN effects_queue.state='leased' THEN effects_queue.lease_token ELSE NULL END,
                           lease_until=CASE WHEN effects_queue.state='leased' THEN effects_queue.lease_until ELSE NULL END,
                           last_error_class=CASE WHEN effects_queue.state='leased'
                                                 THEN effects_queue.last_error_class ELSE NULL END,
                           updated_at=excluded.updated_at",
                    )
                    .bind(in_scope).bind(&effect_id).bind(&key).bind(format!("pending_wakes:{key}"))
                    .bind(ts::enc(*at)).execute(&mut *tx).await?;
                    let queue_id: String = sqlx::query_scalar(
                        "SELECT id FROM effects_queue
                          WHERE scope_id=?1 AND kind='pending_wake' AND effect_key=?2",
                    )
                    .bind(in_scope)
                    .bind(&key)
                    .fetch_one(&mut *tx)
                    .await?;
                    sqlx::query("UPDATE pending_wakes SET effect_id=?4 WHERE scope_id=?1 AND session_id=?2 AND task_id=?3")
                        .bind(in_scope).bind(session.to_string()).bind(req.task.to_string()).bind(queue_id)
                        .execute(&mut *tx).await?;
                }
                crate::store::BacklogDispatchAssignment::Fleet { run, .. } => {
                    if run.task != req.task {
                        return Err(StoreError::Conflict(
                            "fleet run task does not match start task".into(),
                        ));
                    }
                    if let Some(node) = &run.require_node {
                        let eligible: bool = sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM fleet_nodes n
                              WHERE n.scope_id=?1 AND n.name=?2 AND n.status='active'
                                AND n.removed_at IS NULL AND n.last_heartbeat_at>=?3
                                AND EXISTS (SELECT 1 FROM json_each(n.harnesses_json) h
                                             WHERE json_extract(h.value,'$.name')=?4
                                               AND json_extract(h.value,'$.login')='ok'))",
                        )
                        .bind(in_scope)
                        .bind(node)
                        .bind(ts::enc(run.now - crate::store::NODE_OFFLINE_AFTER))
                        .bind(&run.harness)
                        .fetch_one(&mut *tx)
                        .await?;
                        if !eligible {
                            return Err(StoreError::Conflict(
                                "fleet target is no longer eligible".into(),
                            ));
                        }
                    }
                    let inserted = sqlx::query(
                        "INSERT INTO fleet_runs (scope_id,id,task_id,project_id,harness,purpose,
                          status,requested_by,reason,max_runtime_minutes,max_retries,queued_at,
                          require_node,require_labels_json)
                         SELECT ?1,?2,t.id,t.project_id,?3,?4,'queued',?5,?6,?7,?8,?9,?10,?11
                           FROM tasks t WHERE t.scope_id=?1 AND t.id=?12 AND t.status='open'
                             AND t.eligible_host IS NULL
                             AND (t.eligible_harness IS NULL OR t.eligible_harness=?3)
                             AND NOT EXISTS (SELECT 1 FROM fleet_runs r WHERE r.scope_id=?1
                               AND r.task_id=t.id AND r.status IN ('queued','claimed','preparing','running'))
                             AND (?13 IS NULL OR (SELECT COUNT(*) FROM fleet_runs r WHERE r.scope_id=?1
                               AND r.status IN ('queued','claimed','preparing','running')) < ?13)
                             AND (?14=0 OR NOT EXISTS (SELECT 1 FROM sessions s WHERE s.scope_id=?1
                               AND s.wake_task_id=t.id AND s.wake_until>?9))
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(in_scope).bind(run.id.to_string()).bind(&run.harness)
                    .bind(run.purpose.as_str()).bind(&run.requested_by).bind(&run.reason)
                    .bind(i64::from(run.max_runtime_minutes)).bind(i64::from(run.max_retries))
                    .bind(ts::enc(run.now)).bind(&run.require_node)
                    .bind(crate::store::labels_json(&run.require_labels)).bind(req.task.to_string())
                    .bind(run.max_live.map(i64::from)).bind(run.unreserved_only)
                    .execute(&mut *tx).await?.rows_affected() == 1;
                    if !inserted {
                        return Err(StoreError::Conflict("fleet admission refused".into()));
                    }
                    super::fleet::record_run_event(
                        &mut tx,
                        in_scope,
                        run.id,
                        "queued",
                        serde_json::json!({"by": run.requested_by,"purpose":run.purpose.as_str()}),
                        run.now,
                    )
                    .await?;
                }
            }
            let completed = sqlx::query(
                "UPDATE operator_task_dispatches SET completed=1
                  WHERE scope_id=?1 AND token_id=?2 AND request_id=?3 AND task_id=?4",
            )
            .bind(in_scope)
            .bind(token.to_string())
            .bind(request_id.to_string())
            .bind(req.task.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if completed != 1 {
                return Err(StoreError::Conflict("dispatch request changed".into()));
            }
        }
        tx.commit().await?;
        Ok(moved)
    }

    pub(super) async fn transition_task(
        &self,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = transition_in(&mut tx, in_scope, req, None).await?;
        if let Some(done) = &done {
            enqueue_source_lifecycle_in(&mut tx, in_scope, &done.task, req.now).await?;
        }
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn release_stale_holder(
        &self,
        guard: &StaleRelease,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        let in_scope = self.db.scope();
        // One write transaction: SQLite runs no other write (a tool call's touch) until it
        // ends, so the guard read here is the one the transition commits over.
        let mut tx = self.db.write().await?;
        let stale: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM tasks t
              WHERE t.scope_id = ?1 AND t.id = ?2 AND t.owner_session_id = ?3 AND t.version = ?4
                AND t.status IN ('blocked', 'review', 'delivering')
                AND (t.waiting_kind IS NULL OR t.waiting_kind = 'external')
                AND NOT EXISTS (SELECT 1 FROM sessions s
                                 WHERE s.scope_id = ?1 AND s.agent_id = t.owner_agent_id
                                   AND s.last_tool_call_at > ?5)",
        )
        .bind(in_scope)
        .bind(guard.task.to_string())
        .bind(guard.owner.to_string())
        .bind(guard.version)
        .bind(ts::enc(guard.quiet_before))
        .fetch_optional(&mut *tx)
        .await?;
        if stale.is_none() {
            return Ok(None);
        }
        let done = transition_in(&mut tx, in_scope, req, None).await?;
        if let Some(done) = &done {
            enqueue_source_lifecycle_in(&mut tx, in_scope, &done.task, req.now).await?;
        }
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn sweep_closed_parents(
        &self,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Vec<Transitioned>> {
        let in_scope = self.db.scope();
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT p.id FROM tasks p WHERE p.scope_id = ?1 AND p.status = 'blocked'
                AND EXISTS (SELECT 1 FROM tasks c WHERE c.scope_id = ?1 AND c.parent_id = p.id)
                AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.scope_id = ?1
                                 AND c.parent_id = p.id AND c.status NOT IN ('done', 'cancelled'))
                -- Only autonomy's block (as `lift_autonomy_block` reads it), so a deliberate
                -- block never costs a write transaction; the lift checks again under the lock.
                AND (SELECT e.kind = 'blocked'
                            AND COALESCE(json_extract(e.payload, '$.by') = 'autonomy', 0)
                       FROM task_events e
                      WHERE e.scope_id = ?1 AND e.task_id = p.id
                        AND e.kind IN ('blocked', 'block_updated')
                      ORDER BY e.created_at DESC, e.id DESC LIMIT 1) = 1
              ORDER BY p.created_at, p.id",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // One transaction for the batch, so the caller announces every committed move or none.
        let mut tx = self.db.write().await?;
        let mut out = Vec::new();
        for id in ids {
            let parent: TaskId = uuid_of(&id)?;
            let swept = sweep_parent(
                &mut tx,
                in_scope,
                parent,
                &parent_sweep_source(parent, now),
                unblock,
            )
            .await?;
            out.extend(swept);
        }
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn mark_done_subtree(
        &self,
        req: &SubtreeDoneRequest,
    ) -> StoreResult<Option<SubtreeDone>> {
        let in_scope = self.db.scope();
        let root = req.root.task;
        let mut tx = self.db.write().await?;
        let Some(current) = task_locked(&mut tx, in_scope, root).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if !req.root.from.contains(&current.status) {
            tx.rollback().await?;
            return Ok(None);
        }
        // Every descendant, deepest first (a task's depth is its longest path from the root).
        let below: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE sub(id, depth) AS (
                 SELECT id, 1 FROM tasks WHERE scope_id = ?1 AND parent_id = ?2
                 UNION ALL
                 SELECT t.id, s.depth + 1 FROM tasks t JOIN sub s ON t.parent_id = s.id
                  WHERE t.scope_id = ?1)
             SELECT s.id FROM sub s JOIN tasks t ON t.scope_id = ?1 AND t.id = s.id
              GROUP BY s.id, t.created_at
              ORDER BY MAX(s.depth) DESC, t.created_at, s.id",
        )
        .bind(in_scope)
        .bind(root.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let mut transitions = Vec::new();
        let mut order = below
            .iter()
            .map(|i| uuid_of(i))
            .collect::<StoreResult<Vec<TaskId>>>()?;
        order.push(root);
        for id in order {
            let Some(task) = task_locked(&mut tx, in_scope, id).await? else {
                continue;
            };
            // The parent rule can finish a task on the way (a delivering or Axle-made parent).
            if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
                continue;
            }
            let step = subtree_step(&req.root, id, task.status);
            match transition_in(&mut tx, in_scope, &step, None).await? {
                Some(t) => {
                    enqueue_source_lifecycle_in(&mut tx, in_scope, &t.task, req.root.now).await?;
                    transitions.push(t);
                }
                None => {
                    tx.rollback().await?;
                    return Ok(None);
                }
            }
        }
        let Some(root) = task_locked(&mut tx, in_scope, root).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        tx.commit().await?;
        Ok(Some(SubtreeDone { transitions, root }))
    }

    pub(super) async fn set_task_requirements(
        &self,
        req: &RequirementsRequest,
    ) -> StoreResult<RequirementsOutcome> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let previous: Option<String> = sqlx::query_scalar(
            "SELECT requirements_json FROM tasks WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(in_scope)
        .bind(req.task.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(previous) = previous else {
            return Ok(RequirementsOutcome::NotFound);
        };
        let previous: TaskRequirements = serde_json::from_str(&previous)
            .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?;
        if previous == req.requirements {
            // Authorization and status first: an unchanged list is no way around them.
            let task = task_in(&mut tx, in_scope, req.task).await?;
            return Ok(if requirements_editable(&task, req.editor) {
                RequirementsOutcome::Unchanged(task)
            } else {
                RequirementsOutcome::Refused
            });
        }
        let (agent, session) = req.editor.map_or((None, None), |(a, s)| {
            (Some(a.to_string()), Some(s.to_string()))
        });
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET requirements_json = ?2, version = version + 1, updated_at = ?3
              WHERE scope_id = ?1 AND id = ?4
                AND status NOT IN ('done', 'cancelled')
                AND (?5 IS NULL
                     OR created_by_agent_id = ?5
                     OR (owner_session_id = ?6
                         AND status IN ('planning', 'claimed', 'blocked', 'review')))
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(
            serde_json::to_string(&req.requirements)
                .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?,
        )
        .bind(ts::enc(req.event.at))
        .bind(req.task.to_string())
        .bind(agent)
        .bind(session)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        let Some(task) = updated else {
            return Ok(RequirementsOutcome::Refused);
        };
        let mut event = req.event.clone();
        event.kind = TaskEventKind::RequirementsChanged;
        event.payload = Some(requirements_payload(&previous, &req.requirements));
        insert_event(&mut tx, in_scope, &event, req.token).await?;
        tx.commit().await?;
        Ok(RequirementsOutcome::Changed(task))
    }

    pub(super) async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let previous: Option<PreviousTaskEdit> =
            sqlx::query_as("SELECT title, body, docs, eligible_host, eligible_harness, expected_prs FROM tasks WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(req.task.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((title, body, docs, host, harness, expected_prs)) = previous else {
            return Ok(None);
        };
        let docs: Vec<String> = serde_json::from_str(&docs)
            .map_err(|e| StoreError::Corrupt(format!("task docs: {e}")))?;
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET title = COALESCE(?2, title), body = COALESCE(?3, body),
                    docs = COALESCE(?8, docs),
                    expected_prs = CASE WHEN ?10 THEN ?11 ELSE expected_prs END,
                    eligible_host = CASE WHEN ?9 THEN NULL ELSE eligible_host END,
                    eligible_harness = CASE WHEN ?9 THEN NULL ELSE eligible_harness END,
                    version = version + 1, updated_at = ?4
              WHERE scope_id = ?1 AND id = ?5
                AND status NOT IN ('done', 'cancelled')
                AND (NOT ?10 OR (status <> 'delivering'
                     AND (delivery_stage IS NULL OR delivery_stage = 'in_pr')
                     AND NOT EXISTS (SELECT 1 FROM task_stages s WHERE s.task_id = tasks.id
                     AND s.scope_id = ?1 AND s.stage <> 'in_pr')
                     AND NOT EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id
                     AND p.scope_id = ?1 AND p.state = 'merged')))
                AND (created_by_agent_id = ?6
                     OR (owner_session_id = ?7
                         AND status IN ('planning', 'claimed', 'blocked', 'review')))
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(req.title)
        .bind(req.body)
        .bind(ts::enc(req.event.at))
        .bind(req.task.to_string())
        .bind(req.agent.to_string())
        .bind(req.session.to_string())
        .bind(
            req.docs
                .map(|d| serde_json::Value::from(d.to_vec()).to_string()),
        )
        .bind(req.clear_eligibility)
        .bind(req.expected_prs.is_some())
        .bind(req.expected_prs.flatten())
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        if updated.is_some() {
            let mut event = req.event.clone();
            event.payload = Some(edit_payload(
                req,
                title,
                body,
                docs,
                Eligibility { host, harness },
                expected_prs,
            ));
            insert_event(&mut tx, in_scope, &event, req.token).await?;
        }
        tx.commit().await?;
        Ok(updated)
    }

    pub(super) async fn set_task_ranks(
        &self,
        writes: &[RankWrite],
        expect: &[RankWrite],
        priority: Option<crate::domain::Priority>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        // BEGIN IMMEDIATE serialises writers: the checks and the writes see one state.
        let mut tx = self.db.write().await?;
        for (id, rank) in expect {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM tasks WHERE scope_id = ?1 AND id = ?2
                   AND status IN ('open', 'backlog') AND rank IS ?3 AND (?4 IS NULL OR priority = ?4))",
            )
            .bind(in_scope)
            .bind(id.to_string())
            .bind(rank.as_deref())
            .bind(priority.map(|p| p.as_str()))
            .fetch_one(&mut *tx)
            .await?;
            if !held {
                return Ok(false);
            }
        }
        for (id, rank) in writes {
            let done = sqlx::query(
                "UPDATE tasks SET rank = ?2
                  WHERE scope_id = ?1 AND id = ?3 AND status IN ('open', 'backlog')
                    AND (?4 IS NULL OR priority = ?4)",
            )
            .bind(in_scope)
            .bind(rank.as_deref())
            .bind(id.to_string())
            .bind(priority.map(|p| p.as_str()))
            .execute(&mut *tx)
            .await?;
            if done.rows_affected() != 1 {
                return Ok(false);
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn set_task_priority(
        &self,
        req: &PriorityRequest,
    ) -> StoreResult<PriorityOutcome> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT priority FROM tasks WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(req.task.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        let Some(previous) = previous else {
            return Ok(PriorityOutcome::Refused);
        };
        let old: crate::domain::Priority = parse_text(&previous)?;
        if old == req.priority {
            let row = sqlx::query(concat!(
                "SELECT ",
                task_cols!(),
                " FROM tasks WHERE scope_id = ?1 AND id = ?2"
            ))
            .bind(in_scope)
            .bind(req.task.to_string())
            .fetch_one(&mut *tx)
            .await?;
            return Ok(PriorityOutcome::Unchanged(task_from(&row)?));
        }
        let (agent, session) = req.editor.unzip();
        // An agent editor must be the creator or the holding session, and may neither write
        // `urgent` nor change an `urgent` task; `?4 IS NULL` is the human.
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET priority = ?2, version = version + 1, updated_at = ?3
              WHERE scope_id = ?1 AND id = ?4
                AND status NOT IN ('done', 'cancelled')
                AND priority = ?7
                AND (?8 IS NULL OR (status = ?8 AND priority <> 'urgent'))
                AND (?5 IS NULL
                     OR ((created_by_agent_id = ?5
                          OR (owner_session_id = ?6
                              AND status IN ('planning', 'claimed', 'blocked', 'review')))
                         AND priority <> 'urgent' AND ?2 <> 'urgent'))
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(req.priority.as_str())
        .bind(ts::enc(req.event.at))
        .bind(req.task.to_string())
        .bind(agent.map(|a| a.to_string()))
        .bind(session.map(|s| s.to_string()))
        .bind(old.as_str())
        .bind(req.only.map(|s| s.as_str()))
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        let Some(task) = updated else {
            return Ok(PriorityOutcome::Refused);
        };
        let mut event = req.event.clone();
        event.payload = Some(priority_payload(req.priority, old));
        event.note = Some(priority_note(req.priority, old));
        insert_event(&mut tx, in_scope, &event, req.token).await?;
        tx.commit().await?;
        Ok(PriorityOutcome::Changed(task))
    }

    pub(super) async fn session_held_task(
        &self,
        task: TaskId,
        session: SessionId,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM task_events
                            WHERE scope_id = ?1 AND task_id = ?2 AND actor_session_id = ?3
                              AND kind IN ('claimed', 'lease_expired_takeover'))",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .bind(session.to_string())
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: TimeDuration,
    ) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        // Timestamps are fixed-width text, so the per-task expiry is computed in Rust; the
        // write transaction keeps the select and the updates consistent.
        let mut tx = self.db.write().await?;
        let live: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT id, lease_ttl_secs FROM tasks
             WHERE scope_id = ?1 AND owner_session_id = ?2 AND status IN ('claimed', 'planning')
               AND lease_expires_at >= ?3",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(ts::enc(now))
        .fetch_all(&mut *tx)
        .await?;
        for (id, ttl) in &live {
            let ttl = ttl.map_or(default_ttl, TimeDuration::seconds);
            sqlx::query("UPDATE tasks SET lease_expires_at = ?2 WHERE scope_id = ?1 AND id = ?3")
                .bind(in_scope)
                .bind(ts::enc(now + ttl))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(live.len() as u64)
    }

    pub(super) async fn shortest_live_lease(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: TimeDuration,
    ) -> StoreResult<Option<TimeDuration>> {
        let in_scope = self.db.scope();
        let secs: Option<i64> = sqlx::query_scalar(
            "SELECT MIN(COALESCE(lease_ttl_secs, ?4)) FROM tasks
             WHERE scope_id = ?1 AND owner_session_id = ?2 AND status IN ('claimed', 'planning')
               AND lease_expires_at >= ?3",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(ts::enc(now))
        .bind(default_ttl.whole_seconds())
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(secs.map(TimeDuration::seconds))
    }
}
