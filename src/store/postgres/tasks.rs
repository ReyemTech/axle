//! Tasks: insert, read, list, claim, transition, edit, events and leases.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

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

use super::PostgresStore;
use super::common::{
    begin, insert_blocked_by, insert_event, insert_message, insert_task_row, is_subtask,
    live_agent, live_project, live_task, opt_id, parse_text, record_event, sweep_parent, task_from,
    task_lock, task_locked, transition_in, unsatisfied_in, write_task_rows,
};

type PreviousTaskEdit = (
    String,
    String,
    sqlx::types::Json<Vec<String>>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

async fn nesting_setting_in(
    tx: &mut PgConnection,
    scope: &str,
) -> StoreResult<Option<StoredSetting>> {
    let row: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT value FROM settings WHERE scope = $1 AND key = 'work.task_nesting_limit'",
    )
    .bind(scope)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.map(|value| StoredSetting {
        key: "work.task_nesting_limit".into(),
        value,
        updated_at: OffsetDateTime::UNIX_EPOCH,
        updated_by: "system".into(),
    }))
}

async fn nesting_layer_in(
    tx: &mut PgConnection,
    project: Option<uuid::Uuid>,
    path: &'static str,
) -> StoreResult<Option<FileLayer>> {
    let row: Option<(String, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT commit_sha, parsed_json FROM config_snapshots
          WHERE scope_id = axl_current_scope() AND project_id IS NOT DISTINCT FROM $1
            AND path = $2 AND state = 'applied'
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(project)
    .bind(path)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.map(|(commit, parsed)| FileLayer::from_parsed(commit, parsed.as_ref())))
}

async fn nesting_limit_in(tx: &mut PgConnection, project_id: ProjectId) -> StoreResult<u32> {
    let user = nesting_setting_in(tx, "user")
        .await?
        .into_iter()
        .collect::<Vec<_>>();
    let project = nesting_setting_in(tx, &project_id.to_string())
        .await?
        .into_iter()
        .collect::<Vec<_>>();
    let workspace = nesting_layer_in(tx, None, "axle.toml").await?;
    let repo = nesting_layer_in(tx, Some(project_id.as_uuid()), ".axle/config.toml").await?;
    Ok(
        Effective::resolve_layers(&user, Some(&project), &FileLayers { workspace, repo })
            .task_nesting_limit(),
    )
}

pub(super) async fn enqueue_source_lifecycle_in(
    tx: &mut PgConnection,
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
        sqlx::query_scalar::<_, bool>("SELECT COALESCE((SELECT close_issue_on_cancel FROM standing_jobs WHERE scope_id = axl_current_scope() AND id = (SELECT standing_job_id FROM tasks WHERE id = $1)), false)").bind(task.id.as_uuid()).fetch_one(&mut *tx).await?
    } else {
        true
    };
    if !close {
        return Ok(());
    }
    let reason: Option<String> = if task.status == TaskStatus::Cancelled {
        sqlx::query_scalar::<_, Option<String>>("SELECT note FROM task_events WHERE task_id = $1 AND kind IN ('cancelled', 'child_cancelled', 'request_declined') ORDER BY created_at DESC, id DESC LIMIT 1")
            .bind(task.id.as_uuid())
            .fetch_optional(&mut *tx)
            .await?
            .flatten()
    } else {
        None
    };
    let refs = sqlx::query("SELECT source,host,external_id,canonical_url,metadata_json FROM external_refs WHERE task_id=$1")
        .bind(task.id.as_uuid()).fetch_all(&mut *tx).await?;
    for r in refs {
        let source: String = r.try_get("source")?;
        if source != "github" {
            continue;
        }
        let host: String = r.try_get("host")?;
        let external_id: String = r.try_get("external_id")?;
        let url: String = r.try_get("canonical_url")?;
        let metadata: serde_json::Value = r.try_get("metadata_json")?;
        let payload = serde_json::json!({"task_id": task.id, "task_title": task.title, "url": url, "reason": reason.clone(), "metadata": metadata});
        let (id, effect_key) = (
            Uuid::new_v4(),
            format!("task:{}:{key}:{host}:{external_id}", task.id),
        );
        let n = sqlx::query("INSERT INTO task_source_effects (id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES ($1,'github',$2,$3,$4,$5,$6,$7,$8) ON CONFLICT (scope_id,effect_key) DO NOTHING")
            .bind(id).bind(&host).bind(&external_id)
            .bind(&effect_key)
            .bind(kind).bind(payload).bind(now).bind(now)
            .execute(&mut *tx).await?.rows_affected();
        if n == 1 {
            super::task_sources::enqueue_task_source_queue(
                &mut *tx,
                id,
                kind,
                &effect_key,
                now,
                now,
            )
            .await?;
        }
    }
    Ok(())
}

/// Timestamp JSON cutoffs passed to the shared task query builder.
fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .expect("timestamp formats")
}

pub(super) fn event_from(row: &PgRow) -> StoreResult<TaskEvent> {
    let payload: Option<&str> = row.try_get("payload")?;
    Ok(TaskEvent {
        id: row.try_get("id")?,
        task_id: row.try_get::<Uuid, _>("task_id")?.into(),
        at: row.try_get("created_at")?,
        actor: Actor::from_ids(
            opt_id(row, "actor_agent_id")?,
            opt_id(row, "actor_session_id")?,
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
/// `$5` is top_level, `$6` the done mode (`any`/`unseen`/`auto`), `$7` its cutoffs as JSON
/// (`{"*": since, "<project id>": since}`, see `TaskFilter::done_parts`), `$8` the title LIKE
/// pattern (backslash escapes), `$9` the exact priority, `$10` the minimum priority's rank.
macro_rules! task_where {
    () => {
        concat!(
            "($1::uuid IS NULL OR project_id = $1
                    OR EXISTS (SELECT 1 FROM task_projects tp
                               WHERE tp.task_id = tasks.id AND tp.project_id = $1))
               AND ($2::text IS NULL OR status = $2)
               AND ($3::uuid IS NULL OR owner_agent_id = $3)
               AND ($4::uuid IS NULL OR parent_id = $4)
               AND (NOT $5::bool OR parent_id IS NULL)
               AND (status <> 'done' OR $6::text = 'any'
                    OR (acked_at IS NULL
                        AND (($6::text = 'unseen' AND done_at >= COALESCE(
                                  $7::jsonb ->> project_id::text, $7::jsonb ->> '*')::timestamptz)
                             OR ($6::text = 'auto' AND done_at < COALESCE(
                                  $7::jsonb ->> project_id::text, $7::jsonb ->> '*')::timestamptz))))
               AND ($8::text IS NULL OR title ILIKE $8 ESCAPE '\\')
               AND ($9::text IS NULL OR priority = $9)
               AND ($10::bigint IS NULL OR ",
            priority_rank!(),
            " >= $10)
               AND (NOT $11::bool OR status <> 'backlog')
               AND (NOT $12::bool OR plan_only)"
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
macro_rules! parent_above_rule {
    () => {
        "t.owner_session_id IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id = t.id)
         AND NOT EXISTS (SELECT 1 FROM task_events e
                          WHERE e.task_id = t.id AND e.kind = 'moved_under_new_parent')
         AND (EXISTS (SELECT 1 FROM messages m LEFT JOIN agents ma ON ma.id = m.from_agent_id
                       WHERE m.task_id = t.id AND m.kind = 'message'
                         AND COALESCE(ma.merged_into, m.from_agent_id) = t.owner_agent_id
                         AND m.created_at > (
                             SELECT MIN(e.created_at) FROM task_events e
                               LEFT JOIN agents ea ON ea.id = e.actor_agent_id
                              WHERE e.task_id = t.id
                                AND e.kind IN ('claimed', 'lease_expired_takeover')
                                AND COALESCE(ea.merged_into, e.actor_agent_id)
                                    = t.owner_agent_id))
              OR EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = t.id)
              OR EXISTS (SELECT 1 FROM task_workspaces w
                          WHERE w.task_id = t.id AND w.explicit = true
                            AND w.pin_session = t.owner_session_id))
         AND (NOT (t.requires_plan AND t.plan_state = 'approved')
              OR EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = t.id))"
    };
}

/// `req` with its claimant's agent and home project resolved.
async fn live_claim(c: &mut PgConnection, req: &ClaimRequest) -> StoreResult<ClaimRequest> {
    let mut req = req.clone();
    req.claimant.agent = live_agent(c, req.claimant.agent).await?;
    if let Some(p) = req.claimant.project {
        req.claimant.project = Some(live_project(c, p).await?);
    }
    Ok(req)
}

/// The task `id` as read inside a transaction.
async fn task_in(conn: &mut PgConnection, id: TaskId) -> StoreResult<Task> {
    let row = sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks WHERE id = $1"
    ))
    .bind(id.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    task_from(&row)
}

/// `store::eligible` as SQL over the `tasks` row in scope, for picking a candidate in
/// `claim_next_task` (the claim itself decides with `store::eligible`). Uses `$2` harness,
/// `$3` host, `$4` home project.
macro_rules! eligible {
    () => {
        "COALESCE((eligible_harness IS NULL OR eligible_harness = $2::text)
                  AND (eligible_host IS NULL OR eligible_host = $3::text)
                  AND (project_id = $4::uuid OR EXISTS (SELECT 1 FROM task_projects tp
                                                        WHERE tp.task_id = tasks.id
                                                          AND tp.project_id = $4::uuid)),
                  false)"
    };
}

/// The tasks `claim_next_task` picks from: the project's open work and abandoned (expired)
/// claims the claimant is eligible for and no unsatisfied blocker gates. Uses `$1` project,
/// `$5` now, `eligible!`'s `$2` harness, `$3` host, `$4` home project, and the claimant agent
/// at the position the caller passes (`requirements_clear!`). `claimable_tasks` lists the
/// same set.
macro_rules! claimable {
    ($agent:literal, $token:literal) => {
        concat!(
            "project_id = $1
             AND (status = 'open'
                  OR (status IN ('claimed', 'planning') AND lease_expires_at < $5))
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

/// No live fleet run reserves the `tasks` row against the claimant, whose token is bound at
/// `$token`: a run's own token passes (plan §5.2).
macro_rules! unreserved {
    ($token:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM fleet_runs fr
                          WHERE fr.task_id = tasks.id
                            AND fr.status IN ('queued', 'claimed', 'preparing', 'running')
                            AND fr.run_token_id IS DISTINCT FROM ",
            $token,
            "::uuid)"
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
            "NOT EXISTS (SELECT 1 FROM agents ca,
                                   jsonb_array_elements_text(tasks.requirements_json) cr(cap)
                          WHERE ca.id = ",
            $agent,
            "::uuid AND ca.capabilities_json -> cr.cap ->> 'state' = 'incapable')"
        )
    };
}

/// The task requirement hard gate, read in the claim's transaction: the claimant declares
/// none of `requirements` incapable (`store::incapable_requirements`). Unknown passes. The
/// agent row is share-locked, so a concurrent profile change waits for the claim to commit.
async fn requirements_met(
    conn: &mut PgConnection,
    agent: AgentId,
    requirements: &TaskRequirements,
) -> StoreResult<bool> {
    if requirements.is_empty() {
        return Ok(true);
    }
    // Task row, then agent row: the reverse of `fold_agent` and `merge_project` (agents,
    // then tasks). They cannot deadlock: both of those run under `MERGE_LOCK` exclusive,
    // and this claim holds it shared (`begin`), so they never overlap.
    let stored: Option<String> =
        sqlx::query_scalar("SELECT capabilities_json::text FROM agents WHERE id = $1 FOR SHARE")
            .bind(agent.as_uuid())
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

/// The guarded claim inside an open transaction. A `requires_plan` task is claimed into
/// `planning`; a planning task stays planning on a takeover, and a submitted plan (waiting
/// on the human) keeps having no lease. Locks the row first so `previous` is
/// exactly what the guarded update replaces (and the per-task TTL is read under the lock).
async fn claim_locked(
    conn: &mut PgConnection,
    task: TaskId,
    req: &ClaimRequest,
) -> StoreResult<ClaimAttempt> {
    let c = &req.claimant;
    let Some(row) = sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks WHERE id = $1 FOR UPDATE OF tasks"
    ))
    .bind(task.as_uuid())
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
    // Participating projects are only added under the same row lock, so this read is stable.
    let extra: Vec<ProjectId> =
        sqlx::query_scalar::<_, Uuid>("SELECT project_id FROM task_projects WHERE task_id = $1")
            .bind(task.as_uuid())
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(Into::into)
            .collect();
    if !eligible(&previous, &extra, c)
        || !requirements_met(conn, c.agent, &previous.requirements).await?
    {
        return Ok(ClaimAttempt {
            previous: Some(previous),
            eligible: false,
            claimed: None,
            blocked_by: Vec::new(),
            reserved_by: None,
        });
    }

    // A fleet follow-up takes a blocked, review or delivering task over where it stands
    // (plan §5.2): read once here, under the task's row lock.
    let keep = matches!(
        previous.status,
        TaskStatus::Blocked | TaskStatus::Review | TaskStatus::Delivering
    ) && super::fleet::holds_live_run_in(conn, task, c.token).await?;
    let claimed = sqlx::query(concat!(
        "UPDATE tasks
            SET owner_session_id = $2, owner_agent_id = $3,
                status = CASE WHEN status = 'open'
                                   AND (plan_only
                                        OR (requires_plan AND plan_state <> 'approved'))
                                   THEN 'planning'
                              WHEN status = 'planning' THEN 'planning'
                              -- A fleet follow-up takes the task over where it stands.
                              WHEN status IN ('blocked', 'review', 'delivering') AND $8
                                   THEN status
                              ELSE 'claimed' END,
                plan_state = CASE WHEN status = 'open'
                                       AND (plan_only
                                            OR (requires_plan AND plan_state <> 'approved'))
                                       THEN 'drafting'
                                  ELSE plan_state END,
                lease_expires_at = CASE WHEN status = 'planning' AND plan_state = 'submitted'
                                        THEN NULL
                                        WHEN status IN ('blocked', 'review', 'delivering')
                                             AND $8
                                        THEN lease_expires_at
                                        ELSE $4 END,
                lease_epoch = lease_epoch + 1, version = version + 1, updated_at = $5, ",
        claim_block!("$8::boolean"),
        "
          WHERE id = $1 AND ",
        unreserved!("$7"),
        "
            AND (((status = 'open'
                   OR (status IN ('claimed', 'planning') AND lease_expires_at < $5))
                  AND ",
        claim_gate!(),
        ")
                 OR (status IN ('claimed', 'planning', 'blocked', 'review') AND owner_agent_id = $3
                     AND (owner_session_id = $2
                          OR NOT EXISTS (SELECT 1 FROM sessions s
                                          WHERE s.id = tasks.owner_session_id
                                            AND s.last_heartbeat_at >= $6)))
                 -- A fleet follow-up (plan §5.2): the holder is the session of an ended run
                 -- of this task, and the claimant holds the task's live run's token.
                 OR (status IN ('claimed', 'planning', 'blocked', 'review', 'delivering')
                     AND EXISTS (SELECT 1 FROM fleet_runs ended
                                  WHERE ended.task_id = tasks.id
                                    AND ended.session_id = tasks.owner_session_id
                                    AND ended.status NOT IN
                                        ('queued', 'claimed', 'preparing', 'running'))
                     AND EXISTS (SELECT 1 FROM fleet_runs live
                                  WHERE live.task_id = tasks.id
                                    AND live.status IN ('claimed', 'preparing', 'running')
                                    AND live.run_token_id = $7)))
          RETURNING ",
        task_cols!()
    ))
    .bind(task.as_uuid())
    .bind(c.session.as_uuid())
    .bind(c.agent.as_uuid())
    .bind(req.lease_until(&previous))
    .bind(req.now)
    .bind(req.live_since)
    .bind(c.token.as_uuid())
    .bind(keep)
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()?;

    let mut blocked_by = Vec::new();
    let mut reserved_by = None;
    if let Some(task) = &claimed {
        record_event(conn, task, &claim_event(&previous, req), Some(c.token)).await?;
        if task.status == TaskStatus::Claimed {
            enqueue_source_lifecycle_in(conn, task, req.now).await?;
        }
    } else {
        blocked_by = unsatisfied_in(conn, task).await?;
        reserved_by = super::fleet::reserving_run_in(conn, task).await?;
    }
    Ok(ClaimAttempt {
        previous: Some(previous),
        eligible: true,
        claimed,
        blocked_by,
        reserved_by,
    })
}

impl PostgresStore {
    pub(super) async fn revise_task_estimate(
        &self,
        req: &ReviseTaskEstimateRequest,
    ) -> StoreResult<Option<Task>> {
        if req.rationale.trim().is_empty() {
            return Ok(None);
        }
        let mut tx = begin(&self.db).await?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT size FROM tasks WHERE id=$1 FOR UPDATE")
                .bind(req.task.as_uuid())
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
        let updated = sqlx::query(concat!(
            "UPDATE tasks SET size=$1, version=version+1, updated_at=$2 WHERE id=$3 AND status NOT IN ('done', 'cancelled') RETURNING ",
            task_cols!()
        ))
        .bind(size)
        .bind(req.event.at)
        .bind(req.task.as_uuid())
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        if updated.is_some() {
            let mut event = req.event.clone();
            event.kind = TaskEventKind::EstimateRevised;
            event.note = Some(req.rationale.clone());
            event.payload = Some(
                serde_json::json!({"previous_size": previous, "size": size, "rationale": req.rationale}),
            );
            insert_event(&mut tx, &event, req.token).await?;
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
        let mut tx = begin(&self.db).await?;
        // Project, creator and chain ids resolve through merges here, under `MERGE_LOCK`.
        let live = live_task(&mut tx, task).await?;
        let task = &live;
        let mut extras = Vec::with_capacity(extra_projects.len());
        for p in extra_projects {
            extras.push(live_project(&mut tx, *p).await?);
        }
        let extra_projects = extras.as_slice();
        // The lock order (see `TASK_LOCK`): the `blocked-by` links lock their blockers' rows.
        if !blocked_by.is_empty() {
            task_lock(&mut tx).await?;
        }
        let mut sanctioned = task.sanctioned;
        if let Some(parent) = task.parent_id {
            // The lock order (see `TASK_LOCK`): `insert_parent_above` moves the parent and its
            // participating projects under the same lock, so the placement and the project
            // check below see it either before or after, whole. Then the parent's row:
            // FOR SHARE holds off a concurrent claim moving the parent into `planning`, and a
            // release, force-release or cancel that would end the covering rule.
            task_lock(&mut tx).await?;
            if matches!(task.created_by, Actor::Agent(_, _)) {
                let limit = nesting_limit_in(&mut tx, task.project_id).await?;
                let depth: i64 = sqlx::query_scalar(
                    "WITH RECURSIVE up(id, parent_id, depth) AS (
                         SELECT id, parent_id, 0::bigint FROM tasks WHERE id = $1
                         UNION ALL
                         SELECT p.id, p.parent_id, up.depth + 1 FROM tasks p JOIN up ON p.id = up.parent_id)
                     SELECT COALESCE(MAX(depth), 0) FROM up",
                )
                .bind(parent.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
                if u32::try_from(depth.saturating_add(1)).unwrap_or(u32::MAX) > limit {
                    tx.commit().await?;
                    return Ok(TaskInsert::TooDeep);
                }
            }
            let row: Option<(String, bool)> = sqlx::query_as(
                "SELECT CASE WHEN plan_only AND status = 'open' THEN 'backlog' ELSE status END,
                        COALESCE(sanctioned AND (NOT requires_plan OR plan_state = 'approved')
                                   AND owner_session_id = $2
                                   AND status IN ('planning', 'claimed', 'blocked', 'review'),
                                 false)
                   FROM tasks WHERE id = $1 FOR SHARE",
            )
            .bind(parent.as_uuid())
            .bind(cover.map(|c| c.session.as_uuid()))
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
            // The placement, re-decided under the same row lock (which holds off claims,
            // releases and `insert_parent_above`): a running parent that has its own work (or
            // already had a parent put above it) takes the subtask beside it instead.
            let running: Option<i32> = sqlx::query_scalar(concat!(
                "SELECT 1 FROM tasks t
                  WHERE t.id = $1 AND t.status IN ('claimed', 'blocked')
                    AND (EXISTS (SELECT 1 FROM task_events e
                                  WHERE e.task_id = t.id AND e.kind = 'moved_under_new_parent')
                         OR (",
                parent_above_rule!(),
                "))"
            ))
            .bind(parent.as_uuid())
            .fetch_optional(&mut *tx)
            .await?;
            if running.is_some() {
                tx.commit().await?;
                return Ok(TaskInsert::ParentRunning);
            }
            // The subtask's project, checked against the parent as it is now: its own or one
            // it spans (both resolved through merges, under `MERGE_LOCK`).
            let in_project: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM tasks t
                  WHERE t.id = $1
                    AND (t.project_id = $2
                         OR EXISTS (SELECT 1 FROM task_projects p
                                     WHERE p.task_id = t.id AND p.project_id = $2))",
            )
            .bind(parent.as_uuid())
            .bind(task.project_id.as_uuid())
            .fetch_optional(&mut *tx)
            .await?;
            if in_project.is_none() {
                tx.commit().await?;
                return Ok(TaskInsert::ProjectMismatch);
            }
            if cover.is_some() {
                sanctioned &= row.is_some_and(|(_, covered)| covered);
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
        write_task_rows(&mut tx, &task, extra_projects, token, event, first_message).await?;
        insert_blocked_by(&mut tx, task.id, blocked_by, event.at).await?;
        if let Some(r) = source_ref {
            // The lock makes the count and the insert below one step per source and
            // project, so concurrent inserts cannot all read the count under the cap.
            if let Some(cap) = r.cap {
                sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
                    .bind(format!(
                        "axl-ref-cap:{}:{}:{}",
                        self.db.scope_id().as_uuid(),
                        r.source,
                        task.project_id.as_uuid()
                    ))
                    .execute(&mut *tx)
                    .await?;
                let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_refs WHERE scope_id=$1 AND source=$2 AND project_id=$3 AND created_at >= $4")
                    .bind(self.db.scope_id().as_uuid()).bind(&r.source).bind(task.project_id.as_uuid()).bind(cap.since)
                    .fetch_one(&mut *tx).await?;
                if n >= i64::from(cap.max) {
                    tx.rollback().await?;
                    return Ok(TaskInsert::SourceCapped);
                }
            }
            let inserted = sqlx::query("INSERT INTO external_refs (scope_id,source,host,external_id,task_id,project_id,canonical_url,metadata_json,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$9) ON CONFLICT (scope_id,source,host,external_id) DO NOTHING")
                .bind(self.db.scope_id().as_uuid()).bind(&r.source).bind(&r.host).bind(&r.external_id)
                .bind(task.id.as_uuid()).bind(task.project_id.as_uuid()).bind(&r.canonical_url)
                .bind(serde_json::from_str::<serde_json::Value>(&r.metadata_json).map_err(|e| StoreError::Corrupt(format!("metadata_json: {e}")))?)
                .bind(r.created_at).execute(&mut *tx).await?.rows_affected();
            if inserted == 0 {
                let existing: Uuid = sqlx::query_scalar("SELECT task_id FROM external_refs WHERE scope_id=$1 AND source=$2 AND host=$3 AND external_id=$4")
                    .bind(self.db.scope_id().as_uuid()).bind(&r.source).bind(&r.host).bind(&r.external_id)
                    .fetch_one(&mut *tx).await?;
                tx.rollback().await?;
                return Ok(TaskInsert::ExistingSource(existing.into()));
            }
            if let Some(job) = r.standing_job_id {
                sqlx::query("UPDATE tasks SET standing_job_id = $2 WHERE id = $1")
                    .bind(task.id.as_uuid())
                    .bind(job.as_uuid())
                    .execute(&mut *tx)
                    .await?;
            }
            if r.source == "github" {
                let payload = serde_json::json!({"task_id": task.id, "task_title": task.title, "url": r.canonical_url, "metadata": serde_json::from_str::<serde_json::Value>(&r.metadata_json).unwrap_or_default()});
                let (id, effect_key) = (Uuid::new_v4(), format!("task:{}:accepted", task.id));
                let n = sqlx::query("INSERT INTO task_source_effects (id,source,host,external_id,effect_key,kind,payload_json,available_at,created_at) VALUES ($1,'github',$2,$3,$4,'comment_accepted',$5,$6,$6) ON CONFLICT (scope_id,effect_key) DO NOTHING")
                    .bind(id).bind(&r.host).bind(&r.external_id)
                    .bind(&effect_key).bind(payload).bind(r.created_at)
                    .execute(&mut *tx).await?.rows_affected();
                if n == 1 {
                    super::task_sources::enqueue_task_source_queue(
                        &mut tx,
                        id,
                        "comment_accepted",
                        &effect_key,
                        r.created_at,
                        r.created_at,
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
        let id = req.task.as_uuid();
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): this changes the hierarchy other checks walk and
        // the new rows reference two tasks. Then the running task's row.
        task_lock(&mut tx).await?;
        sqlx::query("SELECT id FROM tasks WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        // The placement, re-decided under the lock: still under the parent read, still
        // running and held, no subtasks, never moved, and work of its own.
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks t
              WHERE t.id = $1 AND t.parent_id IS NOT DISTINCT FROM $2::uuid
                AND t.status IN ('claimed', 'blocked') AND ",
            parent_above_rule!()
        ))
        .bind(id)
        .bind(req.previous_parent.map(|p| p.as_uuid()))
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
            let limit = nesting_limit_in(&mut tx, req.child.project_id).await?;
            let depth: i64 = sqlx::query_scalar(
                "WITH RECURSIVE up(id, parent_id, depth) AS (
                     SELECT id, parent_id, 0::bigint FROM tasks WHERE id = $1
                     UNION ALL
                     SELECT p.id, p.parent_id, up.depth + 1 FROM tasks p JOIN up ON p.id = up.parent_id)
                 SELECT COALESCE(MAX(depth), 0) FROM up",
            )
            .bind(running.id.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            if u32::try_from(depth.saturating_add(1)).unwrap_or(u32::MAX) > limit {
                tx.commit().await?;
                return Ok(None);
            }
        }
        // The new parent is held by the running task's holder, as read here; project, creator
        // and chain ids resolve through merges, under `MERGE_LOCK`.
        let (parent, child, claimed) = parent_above_rows(req, &running);
        let parent = live_task(&mut tx, &parent).await?;
        let child = live_task(&mut tx, &child).await?;
        insert_task_row(&mut tx, &parent, req.token).await?;
        // Axle made this parent: it finishes on its own when its last child closes.
        sqlx::query("UPDATE tasks SET auto_parent = true WHERE id = $1")
            .bind(parent.id.as_uuid())
            .execute(&mut *tx)
            .await?;
        // The running task's participating projects move up to the new parent (a subtask
        // belongs to one project); the new subtask is in one of them or the parent's own.
        sqlx::query(
            "INSERT INTO task_projects (task_id, project_id)
             SELECT $1, project_id FROM task_projects WHERE task_id = $2 AND project_id <> $3
             ON CONFLICT DO NOTHING",
        )
        .bind(parent.id.as_uuid())
        .bind(id)
        .bind(parent.project_id.as_uuid())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM task_projects WHERE task_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE tasks SET parent_id = $1, version = version + 1, updated_at = $2
              WHERE id = $3",
        )
        .bind(parent.id.as_uuid())
        .bind(req.moved_event.at)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        insert_task_row(&mut tx, &child, req.token).await?;
        insert_blocked_by(&mut tx, child.id, req.child_blocked_by, req.child_event.at).await?;
        insert_event(&mut tx, req.parent_event, req.token).await?;
        insert_message(&mut tx, req.parent_first, req.token).await?;
        insert_event(&mut tx, &claimed, req.token).await?;
        insert_event(&mut tx, req.moved_event, req.token).await?;
        // The running task's old parent is now its grandparent: relink its merges.
        super::delivery_merges::relink_tasks(&mut tx, &[req.task]).await?;
        insert_event(&mut tx, req.child_event, req.token).await?;
        insert_message(&mut tx, req.child_first, req.token).await?;
        let note = insert_message(&mut tx, req.note, req.token).await?;
        let inserted = ParentInserted {
            parent: task_in(&mut tx, parent.id).await?,
            moved: task_in(&mut tx, req.task).await?,
            child: task_in(&mut tx, child.id).await?,
            note,
        };
        tx.commit().await?;
        Ok(Some(inserted))
    }

    pub(super) async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>> {
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.as_uuid()), Some(s.as_uuid())),
            None => (None, None),
        };
        let mut tx = begin(&self.db).await?;
        // The guard, as a locking read (a no-op addition writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = $1 AND parent_id IS NULL AND status <> 'cancelled'
               AND (status <> 'done' OR $4::boolean)
               AND ($2::uuid IS NULL OR created_by_agent_id = $2
                    OR (owner_session_id = $3::uuid
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))
             FOR UPDATE"
        ))
        .bind(req.task.as_uuid())
        .bind(agent)
        .bind(session)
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
            live.push(live_project(&mut tx, *p).await?);
        }
        for project in &live {
            if *project == task.project_id || added.contains(project) {
                continue;
            }
            let inserted = sqlx::query(
                "INSERT INTO task_projects (task_id, project_id) VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .bind(req.task.as_uuid())
            .bind(project.as_uuid())
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if inserted {
                added.push(*project);
                let name: String =
                    sqlx::query_scalar("SELECT display_name FROM projects WHERE id = $1")
                        .bind(project.as_uuid())
                        .fetch_one(&mut *tx)
                        .await?;
                names.push(name);
            }
        }
        if !added.is_empty() {
            let row = sqlx::query(concat!(
                "UPDATE tasks SET version = version + 1, updated_at = $1 WHERE id = $2
                 RETURNING ",
                task_cols!()
            ))
            .bind(req.event.at)
            .bind(req.task.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            task = task_from(&row)?;
            let mut event = req.event.clone();
            event.payload = Some(projects_added_payload(&added));
            insert_event(&mut tx, &event, req.token).await?;
            let mut note = req.note.clone();
            note.body = projects_added_note(&names);
            insert_message(&mut tx, &note, req.token).await?;
        }
        tx.commit().await?;
        Ok(Some(ProjectsAdded { task, added }))
    }

    pub(super) async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved> {
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.as_uuid()), Some(s.as_uuid())),
            None => (None, None),
        };
        let id = req.task.as_uuid();
        let parent = req.parent.as_uuid();
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): a move changes the hierarchy every other check
        // walks, so moves run one at a time and the guard below (read after the lock) sees
        // every committed move. Then the moved row, then the parent.
        task_lock(&mut tx).await?;
        for row in [id, parent] {
            sqlx::query("SELECT id FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(row)
                .fetch_optional(&mut *tx)
                .await?;
        }
        // The ancestor walk rules out cycles (the task is top-level, so it can only be the
        // parent or an ancestor of it).
        let allowed: Option<i32> = sqlx::query(
            "WITH RECURSIVE ancestors(id, parent_id) AS (
                 SELECT id, parent_id FROM tasks WHERE id = $4
                 UNION
                 SELECT t.id, t.parent_id FROM tasks t JOIN ancestors a ON t.id = a.parent_id
             )
             SELECT 1 AS ok FROM tasks t, tasks p
             WHERE t.id = $1 AND p.id = $4 AND t.parent_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM task_projects x WHERE x.task_id = t.id)
               AND ($2::uuid IS NULL OR t.created_by_agent_id = $2
                    OR (t.owner_session_id = $3::uuid
                        AND t.status IN ('planning', 'claimed', 'blocked', 'review')))
               AND p.status NOT IN ('planning', 'done', 'cancelled')
               AND ((p.status <> 'backlog' AND NOT (p.plan_only AND p.status = 'open'))
                    OR t.status = 'backlog')
               AND (p.project_id = t.project_id
                    OR EXISTS (SELECT 1 FROM task_projects x
                               WHERE x.task_id = p.id AND x.project_id = t.project_id))
               AND NOT EXISTS (SELECT 1 FROM ancestors a WHERE a.id = t.id)",
        )
        .bind(id)
        .bind(agent)
        .bind(session)
        .bind(parent)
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
                     SELECT id, parent_id FROM tasks WHERE id = $2
                     UNION
                     SELECT t.id, t.parent_id FROM tasks t JOIN up ON t.id = up.parent_id),
                 down(id) AS (
                     SELECT id FROM tasks WHERE id = $1
                     UNION
                     SELECT t.id FROM tasks t JOIN down ON t.parent_id = down.id)
             SELECT CAST(w.id AS TEXT) FROM down d JOIN tasks w ON w.id = d.id
              WHERE w.status = 'blocked' AND w.waiting_kind = 'task'
                AND w.waiting_task_id IN (SELECT id FROM up)
              ORDER BY w.created_at, w.id LIMIT 1",
        )
        .bind(id)
        .bind(parent)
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
            "UPDATE tasks SET parent_id = $1, version = version + 1, updated_at = $2
             WHERE id = $3 RETURNING ",
            task_cols!()
        ))
        .bind(parent)
        .bind(req.event.at)
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(StoreError::from)
        .and_then(|row| task_from(&row))?;
        insert_event(&mut tx, &req.event, req.token).await?;
        // A new parent moves the fix-forwards the task's merges link.
        super::delivery_merges::relink_tasks(&mut tx, &[req.task]).await?;
        tx.commit().await?;
        Ok(Moved::Moved(task))
    }

    pub(super) async fn get_tasks(&self, ids: &[TaskId]) -> StoreResult<Vec<Task>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<uuid::Uuid> = ids.iter().map(|i| i.as_uuid()).collect();
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE id = ANY($1)"
        ))
        .bind(ids)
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
                WHERE project_id = $1 AND status NOT IN ('done', 'cancelled')) live
              WHERE n <= $2
             UNION ALL
             (SELECT id, title, status, parent_id FROM tasks
               WHERE project_id = $1 AND status = 'done' AND done_at >= $3
               ORDER BY done_at DESC, id DESC LIMIT $4)",
        )
        .bind(project.as_uuid())
        .bind(DUPLICATE_LIVE_PER_STATUS)
        .bind(now - DUPLICATE_DONE_WINDOW)
        .bind(DUPLICATE_DONE_CAP)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(DuplicateCandidate {
                    id: row.try_get::<Uuid, _>("id")?.into(),
                    title: row.try_get("title")?,
                    status: parse_text(row.try_get("status")?)?,
                    parent_id: opt_id(row, "parent_id")?,
                })
            })
            .collect()
    }

    pub(super) async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE id = $1"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()
    }

    pub(super) async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>> {
        Ok(sqlx::query_scalar::<_, Uuid>(
            "SELECT project_id FROM task_projects WHERE task_id = $1 ORDER BY project_id",
        )
        .bind(id.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .into_iter()
        .map(Into::into)
        .collect())
    }

    pub(super) async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        let (mode, cutoffs) = filter.done_parts(rfc3339);
        // A literal `status = 'done'` lets the planner use the partial index `tasks_done`;
        // `DoneNewest` is only meaningful for done rows, so it always carries it. A plain
        // `parent_id = $4` or `status = $2` in front keeps `tasks_parent` and
        // `tasks_scope_status` usable even in a generic plan of the prepared statement, which
        // cannot use `$4 IS NULL OR parent_id = $4`.
        macro_rules! list_sql {
            ($lead:literal, $tail:expr) => {
                concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks WHERE ",
                    $lead,
                    task_where!(),
                    $tail
                )
            };
        }
        macro_rules! created {
            () => {
                " AND ($13::uuid IS NULL
                    OR (created_at, id) > (SELECT created_at, id FROM tasks WHERE id = $13))
                 ORDER BY created_at, id
                 LIMIT $14"
            };
        }
        let done_only = filter.status == Some(TaskStatus::Done);
        let sql = match (
            filter.order,
            done_only,
            filter.parent.is_some(),
            filter.status.is_some(),
        ) {
            (TaskOrder::DoneNewest, _, _, _) => list_sql!(
                "status = 'done' AND ",
                " AND ($13::uuid IS NULL
                    OR (done_at, id) < (SELECT done_at, id FROM tasks WHERE id = $13))
                 ORDER BY done_at DESC, id DESC
                 LIMIT $14"
            ),
            (TaskOrder::FinishedNewest, _, _, _) => list_sql!(
                "status IN ('done', 'cancelled') AND ",
                " AND ($13::uuid IS NULL
                    OR (COALESCE(done_at, (SELECT e.created_at FROM task_events e
                                            WHERE e.scope_id = tasks.scope_id
                                              AND e.task_id = tasks.id
                                              AND e.kind IN ('cancelled', 'request_declined')
                                            ORDER BY e.created_at DESC, e.id DESC LIMIT 1)), id)
                       < (SELECT COALESCE(cursor_task.done_at,
                                          (SELECT e.created_at FROM task_events e
                                            WHERE e.scope_id = cursor_task.scope_id
                                              AND e.task_id = cursor_task.id
                                              AND e.kind IN ('cancelled', 'request_declined')
                                            ORDER BY e.created_at DESC, e.id DESC LIMIT 1)),
                                 cursor_task.id
                            FROM tasks cursor_task WHERE cursor_task.scope_id = tasks.scope_id
                              AND cursor_task.id = $13))
                 ORDER BY COALESCE(done_at, (SELECT e.created_at FROM task_events e
                                              WHERE e.scope_id = tasks.scope_id
                                                AND e.task_id = tasks.id
                                                AND e.kind IN ('cancelled', 'request_declined')
                                              ORDER BY e.created_at DESC, e.id DESC LIMIT 1)) DESC,
                          id DESC
                 LIMIT $14"
            ),
            (TaskOrder::Created, _, true, _) => list_sql!("parent_id = $4 AND ", created!()),
            (TaskOrder::Created, true, false, _) => list_sql!("status = 'done' AND ", created!()),
            (TaskOrder::Created, false, false, true) => {
                list_sql!("status = $2 AND ", created!())
            }
            (TaskOrder::Created, false, false, false) => list_sql!("", created!()),
        };
        sqlx::query(sql)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(filter.status.map(|s| s.as_str()))
            .bind(filter.owner.map(|a| a.as_uuid()))
            .bind(filter.parent.map(|p| p.as_uuid()))
            .bind(filter.top_level)
            .bind(mode)
            .bind(cutoffs)
            .bind(filter.title.as_deref().map(like_pattern))
            .bind(filter.priority.map(|p| p.as_str()))
            .bind(filter.min_priority.map(|p| p.rank()))
            .bind(filter.hide_backlog)
            .bind(filter.plan_only)
            .bind(filter.after.map(|t| t.as_uuid()))
            .bind(filter.limit.map(i64::from))
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(task_from)
            .collect()
    }

    pub(super) async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        let (mode, cutoffs) = filter.done_parts(rfc3339);
        let sql = if filter.status == Some(TaskStatus::Done) {
            concat!(
                "SELECT COUNT(*) FROM tasks WHERE status = 'done' AND ",
                task_where!()
            )
        } else if filter.status.is_some() {
            // A plain `status = $2` in front keeps `tasks_scope_status` usable in a generic plan.
            concat!(
                "SELECT COUNT(*) FROM tasks WHERE status = $2 AND ",
                task_where!()
            )
        } else {
            concat!("SELECT COUNT(*) FROM tasks WHERE ", task_where!())
        };
        let n: i64 = sqlx::query_scalar(sql)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(filter.status.map(|s| s.as_str()))
            .bind(filter.owner.map(|a| a.as_uuid()))
            .bind(filter.parent.map(|p| p.as_uuid()))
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
        let mut tx = self.db.write().await?;
        insert_event(&mut tx, event, None).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>> {
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note,
                    payload::text AS payload, created_at
             FROM task_events WHERE task_id = $1 ORDER BY created_at, id",
        )
        .bind(id.as_uuid())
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
        before: Option<Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>> {
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note,
                    payload::text AS payload, created_at
             FROM task_events
             WHERE task_id = $1 AND ($2::text IS NULL OR kind = $2)
               AND ($3::uuid IS NULL
                    OR (created_at, id) < (SELECT b.created_at, b.id FROM task_events b
                                           WHERE b.id = $3))
             ORDER BY created_at DESC, id DESC LIMIT $4",
        )
        .bind(id.as_uuid())
        .bind(kind.map(|k| k.as_str()))
        .bind(before)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    pub(super) async fn human_event_devices(&self, id: TaskId) -> StoreResult<Vec<(Uuid, String)>> {
        sqlx::query(
            "SELECT e.id, t.label
               FROM task_events e JOIN tokens t ON t.id = e.token_id
              WHERE e.task_id = $1 AND e.actor_agent_id IS NULL AND t.kind = 'operator'",
        )
        .bind(id.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|r| Ok((r.try_get("id")?, r.try_get("label")?)))
        .collect()
    }

    pub(super) async fn task_events_activity_page(
        &self,
        project: Option<ProjectId>,
        before: Option<Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<crate::store::TaskEventActivity>> {
        let in_scope = self.db.scope_id();
        let rows = sqlx::query(
            "SELECT e.id, e.task_id, e.kind, e.actor_agent_id, e.actor_session_id, e.note,
                    e.payload::text AS payload, e.created_at, t.title AS task_title,
                    t.project_id AS event_project_id
               FROM task_events e JOIN tasks t
                 ON t.scope_id = $1 AND t.scope_id = e.scope_id AND t.id = e.task_id
              WHERE e.scope_id = $1
                AND ($2::uuid IS NULL OR t.project_id = $2 OR EXISTS (
                    SELECT 1 FROM task_projects tp
                     WHERE tp.scope_id = $1 AND tp.scope_id = e.scope_id AND tp.task_id = t.id
                       AND tp.project_id = $2))
                AND ($3::uuid IS NULL OR (e.created_at, e.id) < (
                    SELECT b.created_at, b.id FROM task_events b
                     WHERE b.scope_id = $1 AND b.scope_id = e.scope_id AND b.id = $3))
              ORDER BY e.created_at DESC, e.id DESC LIMIT $4",
        )
        .bind(in_scope.as_uuid())
        .bind(project.map(|id| id.as_uuid()))
        .bind(before)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(crate::store::TaskEventActivity {
                    event: event_from(row)?,
                    task_title: row.try_get("task_title")?,
                    project_id: ProjectId::from(row.try_get::<Uuid, _>("event_project_id")?),
                })
            })
            .collect()
    }

    pub(super) async fn latest_task_events(
        &self,
        ids: &[TaskId],
        kind: TaskEventKind,
    ) -> StoreResult<Vec<TaskEvent>> {
        let ids: Vec<Uuid> = ids.iter().map(|t| t.as_uuid()).collect();
        // Each task's first row in `task_events_page`'s order.
        sqlx::query(
            "SELECT DISTINCT ON (task_id) id, task_id, kind, actor_agent_id, actor_session_id,
                    note, payload::text AS payload, created_at
               FROM task_events
              WHERE scope_id = axl_current_scope() AND task_id = ANY($1) AND kind = $2
              ORDER BY task_id, created_at DESC, id DESC",
        )
        .bind(&ids)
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
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note,
                    payload::text AS payload, created_at
               FROM task_events
              WHERE scope_id = axl_current_scope() AND task_id = $1 AND kind = 'checked'
                AND payload->>'head' = $2
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(task.as_uuid())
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
        let ids: Vec<Uuid> = ids.iter().map(|t| t.as_uuid()).collect();
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note,
                    payload::text AS payload, created_at
               FROM task_events
              WHERE scope_id = axl_current_scope() AND task_id = ANY($1) AND kind = $2
              ORDER BY created_at, id",
        )
        .bind(&ids)
        .bind(kind.as_str())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    pub(super) async fn children_of(&self, parents: &[TaskId]) -> StoreResult<Vec<Task>> {
        let ids: Vec<Uuid> = parents.iter().map(|t| t.as_uuid()).collect();
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE parent_id = ANY($1) ORDER BY created_at, id"
        ))
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    pub(super) async fn task_activity(&self, ids: &[TaskId]) -> StoreResult<Vec<TaskActivity>> {
        let ids: Vec<Uuid> = ids.iter().map(|t| t.as_uuid()).collect();
        let rows = sqlx::query(
            "SELECT t.id AS task_id,
                    (SELECT s.last_tool_call_at FROM sessions s
                      WHERE s.id = t.owner_session_id) AS tool_at,
                    (SELECT MAX(s.last_tool_call_at) FROM sessions s
                      WHERE s.agent_id = t.owner_agent_id) AS agent_tool_at,
                    (SELECT e.created_at FROM task_events e
                      WHERE e.task_id = t.id
                        AND e.kind NOT IN ('needs_you_hidden', 'needs_you_restored')
                      ORDER BY e.created_at DESC, e.id DESC LIMIT 1) AS event_at,
                    (SELECT m.created_at FROM messages m
                      WHERE m.task_id = t.id ORDER BY m.seq DESC LIMIT 1) AS post_at
               FROM tasks t
              WHERE t.id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(TaskActivity {
                    task_id: row.try_get::<Uuid, _>("task_id")?.into(),
                    owner_tool_call_at: row.try_get("tool_at")?,
                    agent_tool_call_at: row.try_get("agent_tool_at")?,
                    last_event_at: row.try_get("event_at")?,
                    last_post_at: row.try_get("post_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn claim_task(
        &self,
        task: TaskId,
        req: &ClaimRequest,
    ) -> StoreResult<ClaimAttempt> {
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): a subtask's claim locks its parent too.
        if is_subtask(&mut tx, task).await? {
            task_lock(&mut tx).await?;
        }
        let req = &live_claim(&mut tx, req).await?;
        let attempt = claim_locked(&mut tx, task, req).await?;
        tx.commit().await?;
        Ok(attempt)
    }

    pub(super) async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>> {
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): the row picked may be a subtask.
        task_lock(&mut tx).await?;
        let req = &live_claim(&mut tx, req).await?;
        let project = live_project(&mut tx, project).await?;
        let c = &req.claimant;
        // Same reclaimable set as the claim guard minus same-agent takeover: open work and
        // abandoned (expired) claims. Rows another claimer has locked are skipped, and
        // `claim_locked` then applies the full guard to the row we locked.
        let picked: Option<Uuid> = sqlx::query_scalar(concat!(
            "SELECT id FROM tasks WHERE ",
            claimable!("$6", "$7"),
            " ORDER BY ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id
              LIMIT 1
              FOR UPDATE SKIP LOCKED"
        ))
        .bind(project.as_uuid())
        .bind(&c.harness)
        .bind(&c.host)
        .bind(c.project.map(|p| p.as_uuid()))
        .bind(req.now)
        .bind(c.agent.as_uuid())
        .bind(c.token.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let claimed = match picked {
            Some(id) => claim_locked(&mut tx, id.into(), req).await?.claimed,
            None => None,
        };
        tx.commit().await?;
        Ok(claimed)
    }

    pub(super) async fn unsatisfied_blockers(&self, task: TaskId) -> StoreResult<Vec<Blocker>> {
        let mut conn = self.db.read().await?;
        unsatisfied_in(&mut conn, task).await
    }

    pub(super) async fn unsatisfied_blockers_of(
        &self,
        tasks: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, Blocker)>> {
        if tasks.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = tasks.iter().map(|t| t.as_uuid()).collect();
        // The same rule as `UNSATISFIED_SQL` (`blockers_clear!`), for many blocked tasks.
        sqlx::query(concat!(
            "SELECT bl.task_id AS blocked, bt.id, bt.title FROM task_links bl
               JOIN tasks bt ON bt.id = bl.target_id
              WHERE bl.task_id = ANY($1) AND bl.kind = 'blocked-by' AND NOT ",
            link_satisfied!("bl.until_stage"),
            " ORDER BY bl.task_id, bt.created_at, bt.id"
        ))
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<Uuid, _>("blocked")?.into(),
                Blocker {
                    id: row.try_get::<Uuid, _>("id")?.into(),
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
        let mut conn = self.db.read().await?;
        let project = live_project(&mut conn, project).await?;
        let home = match claimant.project {
            Some(p) => Some(live_project(&mut conn, p).await?.as_uuid()),
            None => None,
        };
        // One statement, so the total and the page agree.
        let rows = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            ", COUNT(*) OVER () AS claimable_total FROM tasks WHERE ",
            claimable!("$7", "$8"),
            " ORDER BY ",
            priority_rank!(),
            " DESC, rank IS NULL, rank, created_at, id LIMIT $6"
        ))
        .bind(project.as_uuid())
        .bind(&claimant.harness)
        .bind(&claimant.host)
        .bind(home)
        .bind(now)
        .bind(i64::from(limit))
        .bind(claimant.agent.as_uuid())
        .bind(claimant.token.as_uuid())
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
        let mut tx = begin(&self.db).await?;
        // Before any row lock (see `TASK_LOCK`): a concurrent child insert commits first, so
        // the leaf test below sees it.
        task_lock(&mut tx).await?;
        // Not under a task being planned only: its approval returns it to the backlog, which
        // a started child would block.
        let planned: bool = sqlx::query_scalar(
            "WITH RECURSIVE up(id) AS (
                 SELECT parent_id FROM tasks WHERE id = $1 AND parent_id IS NOT NULL
                 UNION
                 SELECT t.parent_id FROM tasks t JOIN up ON t.id = up.id
                  WHERE t.parent_id IS NOT NULL)
             SELECT EXISTS (SELECT 1 FROM tasks
                             WHERE id IN (SELECT id FROM up) AND plan_only
                               AND status IN ('open', 'planning'))",
        )
        .bind(req.task.as_uuid())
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
        // The subtree, the task included: a leaf is sanctioned, a task with children of its
        // own is a container at every level (the wake queue never takes it).
        let mut moved: Vec<Task> = sqlx::query(concat!(
            // A task being planned only (the root too) is not descended into: its subtree
            // stays parked until its plan is decided.
            "WITH RECURSIVE sub(id, planned) AS (
                 SELECT id, plan_only AND status IN ('open', 'planning')
                   FROM tasks WHERE id = $1
                 UNION
                 SELECT t.id, t.plan_only AND t.status IN ('open', 'planning')
                   FROM tasks t JOIN sub ON t.parent_id = sub.id
                  WHERE NOT sub.planned)
             UPDATE tasks
                SET status = 'open', plan_only = false,
                    sanctioned = NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id = tasks.id
                                               AND c.status NOT IN ('done', 'cancelled')),
                    version = version + 1, updated_at = $2
              WHERE status = 'backlog' AND id IN (SELECT id FROM sub)
              RETURNING ",
            task_cols!()
        ))
        .bind(req.task.as_uuid())
        .bind(req.now)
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
                 SELECT parent_id FROM tasks WHERE id = $1 AND parent_id IS NOT NULL
                 UNION
                 SELECT t.parent_id FROM tasks t JOIN up ON t.id = up.id
                  WHERE t.parent_id IS NOT NULL)
             UPDATE tasks
                SET status = 'open', plan_only = false, sanctioned = false,
                    version = version + 1, updated_at = $2
              WHERE status = 'backlog' AND id IN (SELECT id FROM up)
              RETURNING ",
            task_cols!()
        ))
        .bind(req.task.as_uuid())
        .bind(req.now)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(task_from)
        .collect::<StoreResult<_>>()?;
        moved.extend(ancestors);
        for task in &moved {
            let mut event = req.event.clone();
            event.id = Uuid::now_v7();
            event.task_id = task.id;
            event.payload = Some(started_payload(task.id, req.task, !task.sanctioned));
            insert_event(&mut tx, &event, None).await?;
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
                        "SELECT EXISTS (SELECT 1 FROM sessions s JOIN agents a ON a.id=s.agent_id
                            JOIN tasks t ON t.id=$2
                           WHERE s.id=$1 AND a.merged_into IS NULL
                             AND s.last_heartbeat_at >= $3 AND s.turn_state = 'idle'
                             AND s.turn_state_at <= $4 AND s.wake_channel <> 'none'
                             AND (s.wake_until IS NULL OR s.wake_until <= $5)
                             AND (a.project_id=t.project_id OR EXISTS (SELECT 1 FROM task_projects p
                               WHERE p.task_id=t.id AND p.project_id=a.project_id))
                             AND (t.eligible_host IS NULL OR t.eligible_host=a.host)
                             AND (t.eligible_harness IS NULL OR t.eligible_harness=a.harness))",
                    )
                    .bind(session.as_uuid())
                    .bind(req.task.as_uuid())
                    .bind(live_since)
                    .bind(idle_before)
                    .bind(at)
                    .fetch_one(&mut *tx)
                    .await?;
                    if !eligible {
                        return Err(StoreError::Conflict(
                            "dispatch target is no longer eligible".into(),
                        ));
                    }
                    let effect_id = Uuid::now_v7();
                    let key = format!("session:{session}:task:{}", req.task);
                    sqlx::query(
                        "INSERT INTO pending_wakes
                           (session_id,task_id,trigger,from_agent_id,at,effect_id)
                         VALUES ($1,$2,'new_task',NULL,$3,$4)
                         ON CONFLICT (session_id,task_id) WHERE task_id IS NOT NULL DO UPDATE SET
                           trigger=excluded.trigger,from_agent_id=NULL,at=excluded.at",
                    )
                    .bind(session.as_uuid())
                    .bind(req.task.as_uuid())
                    .bind(*at)
                    .bind(effect_id)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "INSERT INTO effects_queue
                           (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,
                            next_attempt_at,created_at,updated_at)
                         VALUES (axl_current_scope(),$1,'pending_wake',$2,$3,'pending',0,8,$4,$4,$4)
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
                    .bind(effect_id).bind(&key).bind(format!("pending_wakes:{key}")).bind(*at)
                    .execute(&mut *tx).await?;
                    let queue_id: Uuid = sqlx::query_scalar(
                        "SELECT id FROM effects_queue WHERE scope_id=axl_current_scope()
                          AND kind='pending_wake' AND effect_key=$1",
                    )
                    .bind(&key)
                    .fetch_one(&mut *tx)
                    .await?;
                    sqlx::query(
                        "UPDATE pending_wakes SET effect_id=$3 WHERE session_id=$1 AND task_id=$2",
                    )
                    .bind(session.as_uuid())
                    .bind(req.task.as_uuid())
                    .bind(queue_id)
                    .execute(&mut *tx)
                    .await?;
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
                              WHERE n.name=$1 AND n.status='active' AND n.removed_at IS NULL
                                AND n.last_heartbeat_at >= $2
                                AND EXISTS (SELECT 1 FROM jsonb_array_elements(n.harnesses_json) h
                                             WHERE h->>'name'=$3 AND h->>'login'='ok'))",
                        )
                        .bind(node)
                        .bind(run.now - crate::store::NODE_OFFLINE_AFTER)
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
                        "INSERT INTO fleet_runs (id,task_id,project_id,harness,purpose,status,
                          requested_by,reason,max_runtime_minutes,max_retries,queued_at,
                          require_node,require_labels_json)
                         SELECT $1,t.id,t.project_id,$2,$3,'queued',$4,$5,$6,$7,$8,$9,$10
                           FROM tasks t WHERE t.id=$11 AND t.status='open'
                             AND t.eligible_host IS NULL
                             AND (t.eligible_harness IS NULL OR t.eligible_harness=$2)
                             AND NOT EXISTS (SELECT 1 FROM fleet_runs r WHERE r.task_id=t.id
                               AND r.status IN ('queued','claimed','preparing','running'))
                             AND ($12::bigint IS NULL OR (SELECT COUNT(*) FROM fleet_runs r
                               WHERE r.status IN ('queued','claimed','preparing','running')) < $12)
                             AND (NOT $13 OR NOT EXISTS (SELECT 1 FROM sessions s
                               WHERE s.wake_task_id=t.id AND s.wake_until>$8))
                         ON CONFLICT DO NOTHING",
                    )
                    .bind(run.id.as_uuid())
                    .bind(&run.harness)
                    .bind(run.purpose.as_str())
                    .bind(&run.requested_by)
                    .bind(&run.reason)
                    .bind(run.max_runtime_minutes as i32)
                    .bind(run.max_retries as i32)
                    .bind(run.now)
                    .bind(&run.require_node)
                    .bind(crate::store::labels_json(&run.require_labels))
                    .bind(req.task.as_uuid())
                    .bind(run.max_live.map(i64::from))
                    .bind(run.unreserved_only)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
                        == 1;
                    if !inserted {
                        return Err(StoreError::Conflict("fleet admission refused".into()));
                    }
                    super::fleet::record_run_event(
                        &mut tx,
                        run.id,
                        "queued",
                        serde_json::json!({"by": run.requested_by,"purpose":run.purpose.as_str()}),
                        run.now,
                    )
                    .await?;
                }
            }
            let completed = sqlx::query(
                "UPDATE operator_task_dispatches SET completed=true
                  WHERE token_id=$1 AND request_id=$2 AND task_id=$3",
            )
            .bind(token.as_uuid())
            .bind(request_id)
            .bind(req.task.as_uuid())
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
        let mut tx = begin(&self.db).await?;
        let done = transition_in(&mut tx, req, None).await?;
        if let Some(done) = &done {
            enqueue_source_lifecycle_in(&mut tx, &done.task, req.now).await?;
        }
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn release_stale_holder(
        &self,
        guard: &StaleRelease,
        req: &TransitionRequest,
    ) -> StoreResult<Option<Transitioned>> {
        let mut tx = begin(&self.db).await?;
        // `TASK_LOCK` first, always: this locks the task row and then the owner's sessions,
        // the reverse of `adopt_orphaned` (session, then its tasks), which also takes
        // `TASK_LOCK` first, so the two serialise instead of deadlocking.
        task_lock(&mut tx).await?;
        let Some(task) = task_locked(&mut tx, guard.task).await? else {
            return Ok(None);
        };
        let Some(agent) = task.owner_agent_id else {
            return Ok(None);
        };
        // `FOR SHARE` on every session of the owner's agent: a tool call (an UPDATE of one of
        // them) in flight is waited for, so the guard's own snapshot below sees it, and one
        // that starts later waits for this transaction. shortcut: a brand-new session of the
        // agent inserted in this window is not locked and can still lose to the release; take a
        // per-agent advisory lock here and in `register_session` if that ever bites.
        sqlx::query("SELECT 1 FROM sessions WHERE agent_id = $1 FOR SHARE")
            .bind(agent.as_uuid())
            .execute(&mut *tx)
            .await?;
        let stale: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM tasks t
              WHERE t.id = $1 AND t.owner_session_id = $2 AND t.version = $3
                AND t.status IN ('blocked', 'review', 'delivering')
                AND (t.waiting_kind IS NULL OR t.waiting_kind = 'external')
                AND NOT EXISTS (SELECT 1 FROM sessions s
                                 WHERE s.agent_id = t.owner_agent_id
                                   AND s.last_tool_call_at > $4)",
        )
        .bind(guard.task.as_uuid())
        .bind(guard.owner.as_uuid())
        .bind(guard.version)
        .bind(guard.quiet_before)
        .fetch_optional(&mut *tx)
        .await?;
        if stale.is_none() {
            return Ok(None);
        }
        let done = transition_in(&mut tx, req, None).await?;
        if let Some(done) = &done {
            enqueue_source_lifecycle_in(&mut tx, &done.task, req.now).await?;
        }
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn sweep_closed_parents(
        &self,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Vec<Transitioned>> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT p.id FROM tasks p WHERE p.status = 'blocked'
                AND EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id = p.id)
                AND NOT EXISTS (SELECT 1 FROM tasks c
                                 WHERE c.parent_id = p.id AND c.status NOT IN ('done', 'cancelled'))
                -- Only autonomy's block (as `lift_autonomy_block` reads it), so a deliberate
                -- block never costs a write transaction; the lift checks again under the lock.
                AND (SELECT e.kind = 'blocked'
                            AND COALESCE(e.payload->>'by' = 'autonomy', false)
                       FROM task_events e
                      WHERE e.task_id = p.id AND e.kind IN ('blocked', 'block_updated')
                      ORDER BY e.created_at DESC, e.id DESC LIMIT 1)
              ORDER BY p.created_at, p.id",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // One transaction for the batch, so the caller announces every committed move or
        // none. The lock order (see `TASK_LOCK`): before any row lock, as it locks several
        // parents, their ancestors and the tasks waiting on them.
        let mut tx = begin(&self.db).await?;
        task_lock(&mut tx).await?;
        let mut out = Vec::new();
        for id in ids {
            let parent: TaskId = id.into();
            let swept =
                sweep_parent(&mut tx, parent, &parent_sweep_source(parent, now), unblock).await?;
            out.extend(swept);
        }
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn mark_done_subtree(
        &self,
        req: &SubtreeDoneRequest,
    ) -> StoreResult<Option<SubtreeDone>> {
        let root = req.root.task;
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): this locks many rows and the tasks waiting on them.
        task_lock(&mut tx).await?;
        let Some(current) = task_locked(&mut tx, root).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        if !req.root.from.contains(&current.status) {
            tx.rollback().await?;
            return Ok(None);
        }
        // Every descendant, deepest first (a task's depth is its longest path from the root).
        let below: Vec<Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE sub(id, depth) AS (
                 SELECT id, 1 FROM tasks WHERE parent_id = $1
                 UNION ALL
                 SELECT t.id, s.depth + 1 FROM tasks t JOIN sub s ON t.parent_id = s.id)
             SELECT s.id FROM sub s JOIN tasks t ON t.id = s.id
              GROUP BY s.id, t.created_at
              ORDER BY MAX(s.depth) DESC, t.created_at, s.id",
        )
        .bind(root.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        let mut order: Vec<TaskId> = below.into_iter().map(TaskId::from).collect();
        order.push(root);
        let mut transitions = Vec::new();
        for id in order {
            let Some(task) = task_locked(&mut tx, id).await? else {
                continue;
            };
            // The parent rule can finish a task on the way (a delivering or Axle-made parent).
            if matches!(task.status, TaskStatus::Done | TaskStatus::Cancelled) {
                continue;
            }
            let step = subtree_step(&req.root, id, task.status);
            match transition_in(&mut tx, &step, None).await? {
                Some(t) => {
                    enqueue_source_lifecycle_in(&mut tx, &t.task, req.root.now).await?;
                    transitions.push(t);
                }
                None => {
                    tx.rollback().await?;
                    return Ok(None);
                }
            }
        }
        let Some(root) = task_locked(&mut tx, root).await? else {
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
        let mut tx = begin(&self.db).await?;
        let previous: Option<String> = sqlx::query_scalar(
            "SELECT requirements_json::text FROM tasks WHERE id = $1 FOR UPDATE",
        )
        .bind(req.task.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(previous) = previous else {
            return Ok(RequirementsOutcome::NotFound);
        };
        let previous: TaskRequirements = serde_json::from_str(&previous)
            .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?;
        if previous == req.requirements {
            // Authorization and status first: an unchanged list is no way around them.
            let task = task_in(&mut tx, req.task).await?;
            return Ok(if requirements_editable(&task, req.editor) {
                RequirementsOutcome::Unchanged(task)
            } else {
                RequirementsOutcome::Refused
            });
        }
        let (agent, session) = req.editor.map_or((None, None), |(a, s)| {
            (Some(a.as_uuid()), Some(s.as_uuid()))
        });
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET requirements_json = $1::jsonb, version = version + 1, updated_at = $2
              WHERE id = $3
                AND status NOT IN ('done', 'cancelled')
                AND ($4::uuid IS NULL
                     OR created_by_agent_id = $4
                     OR (owner_session_id = $5::uuid
                         AND status IN ('planning', 'claimed', 'blocked', 'review')))
              RETURNING ",
            task_cols!()
        ))
        .bind(
            serde_json::to_string(&req.requirements)
                .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?,
        )
        .bind(req.event.at)
        .bind(req.task.as_uuid())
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
        insert_event(&mut tx, &event, req.token).await?;
        tx.commit().await?;
        Ok(RequirementsOutcome::Changed(task))
    }

    pub(super) async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        let mut tx = begin(&self.db).await?;
        let previous: Option<PreviousTaskEdit> =
            sqlx::query_as("SELECT title, body, docs, eligible_host, eligible_harness, expected_prs FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(req.task.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((title, body, sqlx::types::Json(docs), host, harness, expected_prs)) = previous
        else {
            return Ok(None);
        };
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET title = COALESCE($1::text, title), body = COALESCE($2::text, body),
                    docs = COALESCE($7::jsonb, docs),
                    expected_prs = CASE WHEN $9 THEN $10 ELSE expected_prs END,
                    eligible_host = CASE WHEN $8 THEN NULL ELSE eligible_host END,
                    eligible_harness = CASE WHEN $8 THEN NULL ELSE eligible_harness END,
                    version = version + 1, updated_at = $3
              WHERE id = $4
                AND status NOT IN ('done', 'cancelled')
                AND (NOT $9 OR (status <> 'delivering'
                     AND (delivery_stage IS NULL OR delivery_stage = 'in_pr')
                     AND NOT EXISTS (SELECT 1 FROM task_stages s WHERE s.task_id = tasks.id
                     AND s.stage <> 'in_pr')
                     AND NOT EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id
                     AND p.state = 'merged')))
                AND (created_by_agent_id = $5
                     OR (owner_session_id = $6
                         AND status IN ('planning', 'claimed', 'blocked', 'review')))
              RETURNING ",
            task_cols!()
        ))
        .bind(req.title)
        .bind(req.body)
        .bind(req.event.at)
        .bind(req.task.as_uuid())
        .bind(req.agent.as_uuid())
        .bind(req.session.as_uuid())
        .bind(req.docs.map(sqlx::types::Json))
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
            insert_event(&mut tx, &event, req.token).await?;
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
        let mut tx = begin(&self.db).await?;
        // Two moves in one group name the same tasks: locking every named task, in id order,
        // makes the second wait and then see the first's ranks.
        let mut ids: Vec<Uuid> = writes
            .iter()
            .chain(expect)
            .map(|(id, _)| id.as_uuid())
            .collect();
        ids.sort();
        ids.dedup();
        sqlx::query("SELECT id FROM tasks WHERE id = ANY($1) ORDER BY id FOR UPDATE")
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?;
        for (id, rank) in expect {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = $1
                   AND status IN ('open', 'backlog') AND rank IS NOT DISTINCT FROM $2
                   AND ($3::text IS NULL OR priority = $3))",
            )
            .bind(id.as_uuid())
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
                "UPDATE tasks SET rank = $1
                  WHERE id = $2 AND status IN ('open', 'backlog')
                    AND ($3::text IS NULL OR priority = $3)",
            )
            .bind(rank.as_deref())
            .bind(id.as_uuid())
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
        let mut tx = begin(&self.db).await?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT priority FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(req.task.as_uuid())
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
                " FROM tasks WHERE id = $1"
            ))
            .bind(req.task.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            return Ok(PriorityOutcome::Unchanged(task_from(&row)?));
        }
        let (agent, session) = req.editor.unzip();
        // An agent editor must be the creator or the holding session, and may neither write
        // `urgent` nor change an `urgent` task; `$4 IS NULL` is the human.
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET priority = $1::text, version = version + 1, updated_at = $2
              WHERE id = $3
                AND status NOT IN ('done', 'cancelled')
                AND priority = $6::text
                AND ($7::text IS NULL OR (status = $7::text AND priority <> 'urgent'))
                AND ($4::uuid IS NULL
                     OR ((created_by_agent_id = $4
                          OR (owner_session_id = $5
                              AND status IN ('planning', 'claimed', 'blocked', 'review')))
                         AND priority <> 'urgent' AND $1::text <> 'urgent'))
              RETURNING ",
            task_cols!()
        ))
        .bind(req.priority.as_str())
        .bind(req.event.at)
        .bind(req.task.as_uuid())
        .bind(agent.map(|a| a.as_uuid()))
        .bind(session.map(|s| s.as_uuid()))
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
        insert_event(&mut tx, &event, req.token).await?;
        tx.commit().await?;
        Ok(PriorityOutcome::Changed(task))
    }

    pub(super) async fn session_held_task(
        &self,
        task: TaskId,
        session: SessionId,
    ) -> StoreResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM task_events
                            WHERE task_id = $1 AND actor_session_id = $2
                              AND kind IN ('claimed', 'lease_expired_takeover'))",
        )
        .bind(task.as_uuid())
        .bind(session.as_uuid())
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<u64> {
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): one statement, all the session's leases.
        task_lock(&mut tx).await?;
        let done = sqlx::query(
            "UPDATE tasks
                SET lease_expires_at = $1
                    + make_interval(secs => COALESCE(lease_ttl_secs, $3)::double precision)
              WHERE owner_session_id = $2 AND status IN ('claimed', 'planning')
                AND lease_expires_at >= $1",
        )
        .bind(now)
        .bind(session.as_uuid())
        .bind(default_ttl.whole_seconds())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }

    pub(super) async fn shortest_live_lease(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<Option<Duration>> {
        let secs: Option<i64> = sqlx::query_scalar(
            "SELECT MIN(COALESCE(lease_ttl_secs, $3)) FROM tasks
              WHERE owner_session_id = $2 AND status IN ('claimed', 'planning')
                AND lease_expires_at >= $1",
        )
        .bind(now)
        .bind(session.as_uuid())
        .bind(default_ttl.whole_seconds())
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(secs.map(Duration::seconds))
    }
}
