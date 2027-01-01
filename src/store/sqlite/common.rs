//! Helpers more than one area uses: row mappers, column macros, the `live_*` guards, event
//! recording and the shared transition and insert paths.

use std::str::FromStr;
use std::sync::LazyLock;

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::delivery::stages::{ChildState, STAGE_RANK_SQL};
use crate::domain::{
    Actor, Address, Agent, AgentId, BlockDetail, DeliveryStage, DependUntil, Eligibility, Message,
    MessageKind, ProjectDelivery, ProjectId, Session, Task, TaskEvent, TaskId, TaskPr, TaskStatus,
    TokenId, WaitingOn,
};
use crate::store::{
    AutoFinish, Blocker, LeaseUpdate, MAX_LINKS, NoticeKind, ParentMove, ParentState, ParentStep,
    Reached, ReachedDetail, ScopeKeyKind, StoreError, StoreResult, TransitionRequest, Transitioned,
    UnblockRule, Unblocked, auto_finish, auto_finish_event, block_previous_payload, child_event,
    children_complete_event, closes_child, fyi_message, options_to, parent_move_event, push_moved,
    recompute_parent, released_records, send_time_recipient, stages_from_json, stages_to_json,
    unblocked_records,
};

/// Fixed-width timestamp text: `2026-11-27T09:00:00.000000Z`.
pub(super) mod ts {
    use time::format_description::well_known::Rfc3339;
    use time::macros::format_description;
    use time::{OffsetDateTime, UtcOffset};

    use crate::store::StoreError;

    pub fn enc(t: OffsetDateTime) -> String {
        t.to_offset(UtcOffset::UTC)
            .format(format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
            ))
            .expect("timestamp formats")
    }

    pub fn dec(s: &str) -> Result<OffsetDateTime, StoreError> {
        OffsetDateTime::parse(s, &Rfc3339).map_err(|e| StoreError::Corrupt(format!("{s}: {e}")))
    }
}

pub(super) fn uuid_of<T: From<uuid::Uuid>>(s: &str) -> StoreResult<T> {
    uuid::Uuid::parse_str(s)
        .map(T::from)
        .map_err(|e| StoreError::Corrupt(format!("{s}: {e}")))
}

pub(super) fn opt_uuid<T: From<uuid::Uuid>>(row: &SqliteRow, col: &str) -> StoreResult<Option<T>> {
    let v: Option<&str> = row.try_get(col)?;
    v.map(uuid_of).transpose()
}

pub(super) fn parse_text<T: FromStr<Err = String>>(s: &str) -> StoreResult<T> {
    s.parse().map_err(StoreError::Corrupt)
}

/// The project `id` now is: itself, or the project a merge folded it into.
pub(super) async fn live_project(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: ProjectId,
) -> StoreResult<ProjectId> {
    let live: String = sqlx::query_scalar(
        "SELECT COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1 AND id = ?2), ?2)",
    )
    .bind(in_scope)
    .bind(id.to_string())
    .fetch_one(&mut *c)
    .await?;
    uuid_of(&live)
}

/// The agent `id` now is: itself, or the agent a merge folded it into.
pub(super) async fn live_agent(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: AgentId,
) -> StoreResult<AgentId> {
    let live: String = sqlx::query_scalar(
        "SELECT COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1 AND id = ?2), ?2)",
    )
    .bind(in_scope)
    .bind(id.to_string())
    .fetch_one(&mut *c)
    .await?;
    uuid_of(&live)
}

pub(super) async fn live_actor(
    c: &mut SqliteConnection,
    in_scope: &str,
    actor: Actor,
) -> StoreResult<Actor> {
    Ok(match actor {
        Actor::Agent(a, s) => Actor::Agent(live_agent(c, in_scope, a).await?, s),
        Actor::Human => Actor::Human,
    })
}

/// `task` with every project and agent id it stores resolved (see `merge_project`'s rule):
/// its project, its creator, and the projects of its request chain.
pub(super) async fn live_task(
    c: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
) -> StoreResult<Task> {
    let mut live = task.clone();
    live.project_id = live_project(c, in_scope, task.project_id).await?;
    live.created_by = live_actor(c, in_scope, task.created_by).await?;
    for p in &mut live.request_chain {
        *p = live_project(c, in_scope, *p).await?;
    }
    Ok(live)
}

/// `m` with every project and agent id it stores resolved (see `merge_project`'s rule).
pub(super) async fn live_message(
    c: &mut SqliteConnection,
    in_scope: &str,
    m: &Message,
) -> StoreResult<Message> {
    let mut m = m.clone();
    if let Some(p) = m.project_id {
        m.project_id = Some(live_project(c, in_scope, p).await?);
    }
    m.to = match m.to {
        Address::Project(p) => Address::Project(live_project(c, in_scope, p).await?),
        Address::Agent(a) => Address::Agent(live_agent(c, in_scope, a).await?),
        other => other,
    };
    m.from = live_actor(c, in_scope, m.from).await?;
    Ok(m)
}

/// Reads agent columns, optionally prefixed (`a_id`, ...) for joined rows.
pub(super) fn agent_from(row: &SqliteRow, p: &str) -> StoreResult<Agent> {
    let project: Option<&str> = row.try_get(format!("{p}project_id").as_str())?;
    Ok(Agent {
        id: uuid_of(row.try_get(format!("{p}id").as_str())?)?,
        project_id: project.map(uuid_of).transpose()?,
        host: row.try_get(format!("{p}host").as_str())?,
        harness: row.try_get(format!("{p}harness").as_str())?,
        created_at: ts::dec(row.try_get(format!("{p}created_at").as_str())?)?,
    })
}

pub(super) fn opt_ts(row: &SqliteRow, col: &str) -> StoreResult<Option<OffsetDateTime>> {
    let text: Option<&str> = row.try_get(col)?;
    text.map(ts::dec).transpose()
}

pub(super) fn session_from(row: &SqliteRow) -> StoreResult<Session> {
    Ok(Session {
        id: uuid_of(row.try_get("id")?)?,
        agent_id: uuid_of(row.try_get("agent_id")?)?,
        token_id: uuid_of(row.try_get("token_id")?)?,
        started_at: ts::dec(row.try_get("started_at")?)?,
        last_heartbeat_at: ts::dec(row.try_get("last_heartbeat_at")?)?,
        last_tool_call_at: ts::dec(row.try_get("last_tool_call_at")?)?,
        turn_state: parse_text(row.try_get("turn_state")?)?,
        turn_state_at: opt_ts(row, "turn_state_at")?,
        wake_channel: parse_text(row.try_get("wake_channel")?)?,
        wake_task_id: opt_uuid(row, "wake_task_id")?,
        wake_until: opt_ts(row, "wake_until")?,
        last_woken_at: opt_ts(row, "last_woken_at")?,
        run_id: row.try_get("run_id")?,
        bundle_rev: row.try_get("bundle_rev")?,
        account_name: row.try_get("account_name")?,
    })
}

/// A request chain as a JSON array of project id strings.
pub(super) fn request_chain_json(chain: &[ProjectId]) -> String {
    serde_json::Value::from(chain.iter().map(ToString::to_string).collect::<Vec<_>>()).to_string()
}

pub(super) fn task_from(row: &SqliteRow) -> StoreResult<Task> {
    let lease: Option<&str> = row.try_get("lease_expires_at")?;
    let done: Option<&str> = row.try_get("done_at")?;
    let acked: Option<&str> = row.try_get("acked_at")?;
    Ok(Task {
        id: uuid_of(row.try_get("id")?)?,
        project_id: uuid_of(row.try_get("project_id")?)?,
        parent_id: opt_uuid(row, "parent_id")?,
        title: row.try_get("title")?,
        body: row.try_get("body")?,
        status: parse_text(row.try_get("status")?)?,
        owner_session_id: opt_uuid(row, "owner_session_id")?,
        owner_agent_id: opt_uuid(row, "owner_agent_id")?,
        lease_expires_at: lease.map(ts::dec).transpose()?,
        lease_epoch: row.try_get("lease_epoch")?,
        lease_ttl: row
            .try_get::<Option<i64>, _>("lease_ttl_secs")?
            .map(TimeDuration::seconds),
        eligibility: Eligibility {
            harness: row.try_get("eligible_harness")?,
            host: row.try_get("eligible_host")?,
        },
        created_by: Actor::from_ids(
            opt_uuid(row, "created_by_agent_id")?,
            opt_uuid(row, "created_by_session_id")?,
        ),
        created_at: ts::dec(row.try_get("created_at")?)?,
        updated_at: ts::dec(row.try_get("updated_at")?)?,
        done_at: done.map(ts::dec).transpose()?,
        acked_at: acked.map(ts::dec).transpose()?,
        version: row.try_get("version")?,
        expected_prs: row.try_get("expected_prs")?,
        requires_plan: row.try_get("requires_plan")?,
        plan_state: parse_text(row.try_get("plan_state")?)?,
        block: block_from(row)?,
        delivery_stage: row
            .try_get::<Option<String>, _>("delivery_stage")?
            .map(|s| parse_text(&s))
            .transpose()?,
        sanctioned: row.try_get("sanctioned")?,
        request_depth: u32::try_from(row.try_get::<i64, _>("request_depth")?)
            .map_err(|e| StoreError::Corrupt(format!("request_depth: {e}")))?,
        origin_task_id: opt_uuid(row, "origin_task_id")?,
        request_chain: {
            let chain: Vec<String> = serde_json::from_str(row.try_get("request_chain")?)
                .map_err(|e| StoreError::Corrupt(format!("request_chain: {e}")))?;
            chain
                .iter()
                .map(|id| uuid_of(id))
                .collect::<StoreResult<_>>()?
        },
        request_dedupe_key: row.try_get("request_dedupe_key")?,
        priority: parse_text(&row.try_get::<String, _>("priority")?)?,
        rank: row.try_get("rank")?,
        size: serde_json::from_str(&format!("\"{}\"", row.try_get::<String, _>("size")?))
            .map_err(|e| StoreError::Corrupt(format!("task size: {e}")))?,
        requirements: serde_json::from_str(row.try_get::<String, _>("requirements_json")?.as_str())
            .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?,
        plan_only: row.try_get("plan_only")?,
        docs: serde_json::from_str(row.try_get::<String, _>("docs")?.as_str())
            .map_err(|e| StoreError::Corrupt(format!("task docs: {e}")))?,
    })
}

/// A dependency's `until` column (`col`): `Some` (a `NULL` reading as `merged`) when the
/// row's kind column (`kind_col`) is a task wait or a `blocked-by` link, else `None`.
pub(super) fn until_of(
    row: &SqliteRow,
    kind_col: &str,
    col: &str,
) -> StoreResult<Option<DependUntil>> {
    let kind: Option<&str> = row.try_get(kind_col)?;
    if !matches!(kind, Some("task" | "blocked-by")) {
        return Ok(None);
    }
    Ok(Some(
        row.try_get::<Option<&str>, _>(col)?
            .map(parse_text)
            .transpose()?
            .unwrap_or(DependUntil::Merged),
    ))
}

pub(super) fn block_from(row: &SqliteRow) -> StoreResult<Option<BlockDetail>> {
    let Some(reason) = row.try_get::<Option<String>, _>("block_reason")? else {
        return Ok(None);
    };
    let since: Option<&str> = row.try_get("blocked_at")?;
    Ok(Some(BlockDetail {
        reason,
        since: since.map(ts::dec).transpose()?,
        waiting_on: WaitingOn::from_columns(
            row.try_get("waiting_kind")?,
            opt_uuid(row, "waiting_task_id")?,
            row.try_get("waiting_text")?,
        ),
        unblock: row.try_get("unblock_text")?,
        until: until_of(row, "waiting_kind", "waiting_until")?,
        ask: row.try_get("block_ask")?,
        options: serde_json::from_str(row.try_get::<&str, _>("block_options")?)
            .map_err(|e| StoreError::Corrupt(format!("block options: {e}")))?,
        question_revision: row.try_get("block_question_revision")?,
        question_since: row
            .try_get::<Option<&str>, _>("block_question_at")?
            .map(ts::dec)
            .transpose()?,
    }))
}

/// The columns `delivery_from` reads.
macro_rules! delivery_cols {
    () => {
        "project_id, stages, repo, github_enabled, release_source, tag_pattern, deploy_source,
         required_environment, updated_at"
    };
}

pub(super) fn delivery_from(row: &SqliteRow) -> StoreResult<ProjectDelivery> {
    Ok(ProjectDelivery {
        project_id: uuid_of(row.try_get("project_id")?)?,
        stages: stages_from_json(row.try_get("stages")?)?,
        repo: row.try_get("repo")?,
        github_enabled: row.try_get("github_enabled")?,
        release_source: parse_text(row.try_get("release_source")?)?,
        tag_pattern: row.try_get("tag_pattern")?,
        deploy_source: parse_text(row.try_get("deploy_source")?)?,
        required_environment: row.try_get("required_environment")?,
        updated_at: ts::dec(row.try_get("updated_at")?)?,
    })
}

/// Writes the project's delivery settings row (insert or replace).
pub(super) async fn upsert_delivery(
    c: &mut SqliteConnection,
    in_scope: &str,
    d: &ProjectDelivery,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO project_delivery
             (scope_id, project_id, stages, repo, github_enabled, release_source, tag_pattern,
              deploy_source, required_environment, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (project_id) DO UPDATE
            SET stages = excluded.stages, repo = excluded.repo,
                github_enabled = excluded.github_enabled,
                release_source = excluded.release_source,
                tag_pattern = excluded.tag_pattern,
                deploy_source = excluded.deploy_source,
                required_environment = excluded.required_environment,
                updated_at = excluded.updated_at",
    )
    .bind(in_scope)
    .bind(d.project_id.to_string())
    .bind(stages_to_json(&d.stages))
    .bind(&d.repo)
    .bind(d.github_enabled)
    .bind(d.release_source.as_str())
    .bind(&d.tag_pattern)
    .bind(d.deploy_source.as_str())
    .bind(&d.required_environment)
    .bind(ts::enc(d.updated_at))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// A row's `delivery_stage`.
pub(super) fn opt_stage(row: &SqliteRow) -> StoreResult<Option<DeliveryStage>> {
    row.try_get::<Option<&str>, _>("delivery_stage")?
        .map(parse_text)
        .transpose()
}

/// Task columns as a literal, so queries stay static SQL.
macro_rules! task_cols {
    () => {
        "id, project_id, parent_id, title, body, status, owner_session_id, owner_agent_id,
         lease_expires_at, lease_epoch, lease_ttl_secs, eligible_harness, eligible_host,
         created_by_agent_id, created_by_session_id, created_at, updated_at, version,
         requires_plan, plan_state, done_at, acked_at, block_reason, blocked_at, waiting_kind,
         waiting_task_id, waiting_text, unblock_text, sanctioned, request_depth,
         origin_task_id, request_chain, request_dedupe_key, delivery_stage, priority,
         waiting_until, rank, size, requirements_json, plan_only, docs, expected_prs,
         block_ask, block_options, block_question_revision, block_question_at"
    };
}

/// A task's `priority` as a number for `ORDER BY … DESC` and `>=` filters: 3 urgent, 2 high,
/// 1 normal, 0 low (`Priority::rank`).
macro_rules! priority_rank {
    () => {
        "CASE priority WHEN 'urgent' THEN 3 WHEN 'high' THEN 2 WHEN 'normal' THEN 1 ELSE 0 END"
    };
}

/// Whether the blocker row aliased `bt` satisfies a dependency waiting for the `until` in
/// `$until` (a column or a bound parameter; `NULL` reads as `merged`), in scope `?1`: it is
/// `done` or `cancelled`, or its own delivery stage (its `task_stages`) ranks at or above
/// `until` (`DependUntil::satisfied`; `done` ranks above every stage). The one rule behind
/// the claim gate (`blockers_clear!`), `UNSATISFIED_SQL`, `unsatisfied_blockers_of`,
/// `wait_allowed` and `unblock_waiting`'s selection; a wait additionally ignores a
/// cancelled target.
macro_rules! link_satisfied {
    ($until:literal) => {
        concat!(
            "(bt.status IN ('done', 'cancelled')
              OR EXISTS (SELECT 1 FROM task_stages bs
                          WHERE bs.scope_id = ?1 AND bs.task_id = bt.id
                            AND ",
            $crate::delivery::stages::stage_rank_sql!("bs.stage"),
            " >= ",
            $crate::delivery::stages::until_rank_sql!($until),
            "))"
        )
    };
}

/// The claim gate: no unsatisfied `blocked-by` blocker of the `tasks` row (or the row aliased
/// `$t`) in scope `?1`: every blocker satisfies its link's `until_stage`
/// (`link_satisfied!`). Every reader of the rule uses this fragment (or `UNSATISFIED_SQL`,
/// its list form).
macro_rules! blockers_clear {
    () => {
        blockers_clear!("tasks")
    };
    ($t:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM task_links bl
                           JOIN tasks bt ON bt.scope_id = ?1 AND bt.id = bl.target_id
                          WHERE bl.scope_id = ?1 AND bl.task_id = ",
            $t,
            ".id AND bl.kind = 'blocked-by' AND NOT ",
            link_satisfied!("bl.until_stage"),
            ")"
        )
    };
}

/// The claim and queue gate: `blockers_clear!`, except that a `plan_only` task (the owner's
/// Plan this) passes it, since planning does not need its blockers done; building does, and
/// Start clears `plan_only` (axl-8e68901f).
macro_rules! claim_gate {
    () => {
        claim_gate!("tasks")
    };
    ($t:literal) => {
        concat!("(", $t, ".plan_only = 1 OR ", blockers_clear!($t), ")")
    };
}

/// The queue's "has work of its own" rule for task `$t` (scope `?1`): a leaf, or a parent with
/// a child still actionable, i.e. not `delivering` or `done` and not at `merged` or later. A
/// parent whose every child is delivered or done, with no open PR of its own (its own CI or
/// conflict fix is work), is not routed, ticked or reserved for.
macro_rules! queue_has_work {
    () => {
        queue_has_work!("tasks")
    };
    ($t:literal) => {
        concat!(
            "(EXISTS (SELECT 1 FROM task_prs pr WHERE pr.scope_id = ?1 AND pr.task_id = ",
            $t,
            ".id AND pr.state = 'open') OR NOT EXISTS (SELECT 1 FROM tasks ch WHERE ch.scope_id = ?1 AND ch.parent_id = ",
            $t,
            ".id) OR EXISTS (SELECT 1 FROM tasks ch WHERE ch.scope_id = ?1 AND ch.parent_id = ",
            $t,
            ".id AND ch.status NOT IN ('delivering', 'done')
                AND NOT EXISTS (SELECT 1 FROM task_stages st
                                 WHERE st.scope_id = ?1 AND st.task_id = ch.id
                                   AND st.stage IN ('merged', 'released', 'deployed'))))"
        )
    };
}

/// `SET` assignments that empty a task's block detail (a literal, so queries stay static).
macro_rules! clear_block {
    () => {
        "block_reason = NULL, blocked_at = NULL, waiting_kind = NULL, waiting_task_id = NULL,
         waiting_text = NULL, unblock_text = NULL, waiting_until = NULL, block_ask = NULL,
         block_options = '[]', block_question_at = NULL"
    };
}

/// Whether task `$id`'s top-level ancestor (scope `?1`) is acked: a subtask that reaches
/// `done` under it is acked with it, since the board only offers top-level tasks to ack.
macro_rules! top_acked {
    ($id:literal) => {
        concat!(
            "EXISTS (WITH RECURSIVE up(id, parent_id, acked_at) AS (
                         SELECT p.id, p.parent_id, p.acked_at FROM tasks c
                           JOIN tasks p ON p.scope_id = ?1 AND p.id = c.parent_id
                          WHERE c.scope_id = ?1 AND c.id = ",
            $id,
            "
                         UNION
                         SELECT t.id, t.parent_id, t.acked_at FROM tasks t
                           JOIN up ON t.id = up.parent_id
                          WHERE t.scope_id = ?1)
                     SELECT 1 FROM up WHERE up.parent_id IS NULL AND up.acked_at IS NOT NULL)"
        )
    };
}

pub(super) async fn insert_event(
    conn: &mut SqliteConnection,
    in_scope: &str,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<()> {
    let token = crate::store::token_for(event.actor, token);
    let (agent, session) = live_actor(&mut *conn, in_scope, event.actor).await?.ids();
    sqlx::query(
        "INSERT INTO task_events
             (scope_id, id, task_id, kind, actor_agent_id, actor_session_id, token_id, note,
              payload, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )
    .bind(in_scope)
    .bind(event.id.to_string())
    .bind(event.task_id.to_string())
    .bind(event.kind.as_str())
    .bind(agent.map(|a| a.to_string()))
    .bind(session.map(|s| s.to_string()))
    .bind(token.map(|t| t.to_string()))
    .bind(&event.note)
    .bind(event.payload.as_ref().map(|p| p.to_string()))
    .bind(ts::enc(event.at))
    .execute(&mut *conn)
    .await?;
    close_task_delegations(&mut *conn, in_scope, event.task_id, event.at).await?;
    // A status, plan or wait change records an event after it: the plan and blocked
    // episodes follow the row in this transaction.
    super::delivery_waits::follow_task_event(&mut *conn, in_scope, event).await?;
    // The task's timeline spans follow the same row (`store::task_spans`).
    super::task_spans::follow_task_event(&mut *conn, in_scope, event).await?;
    // Every change to a task's flow marks (created, claimed, done, reopened, a stage)
    // records an event after it: the task-flow rollup follows in this transaction.
    super::task_flow::refresh_task_flow(conn, in_scope, event.task_id).await
}

/// The task's outcome closes its delegations: when `task` is `done` or `cancelled`, every
/// `active` delegation linked to it becomes `done` (finished at `at`). Every status change
/// records an event, so `insert_event` runs this inside the change's transaction.
async fn close_task_delegations(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    at: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE delegations
            SET status = 'done', finished_at = COALESCE(finished_at, ?2), finished_by = 'task'
          WHERE scope_id = ?1 AND task_id = ?3 AND status = 'active'
            AND EXISTS (SELECT 1 FROM tasks
                         WHERE scope_id = ?1 AND id = ?3 AND status IN ('done', 'cancelled'))",
    )
    .bind(in_scope)
    .bind(ts::enc(at))
    .bind(task.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Appends `event` to the task's history, then runs the parent rule up the tree (see
/// `parent_step`). Runs inside the write transaction of the task's change. Returns the tasks
/// on which this change recorded `children_complete` (it closed that task's last open
/// child), lowest first (see `Transitioned::children_complete`).
pub(super) async fn record_event(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<Vec<TaskId>> {
    record_event_into(conn, in_scope, task, event, token, &mut Vec::new()).await
}

/// `record_event`, adding to `moved` every ancestor the parent rule changed. A parent the
/// rule moved records its own event, which runs the rule for the grandparent in turn.
pub(super) async fn record_event_into(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
    event: &TaskEvent,
    token: Option<TokenId>,
    moved: &mut Vec<Task>,
) -> StoreResult<Vec<TaskId>> {
    insert_event(conn, in_scope, event, token).await?;
    let mut closed = Vec::new();
    let (mut child, mut source) = (task.clone(), event.clone());
    while let Some(parent) = child.parent_id {
        match parent_step(conn, in_scope, &child, parent, &source, token).await? {
            ParentStep::Unchanged => break,
            ParentStep::ChildrenComplete(updated) => {
                if let Some(p) = updated {
                    push_moved(moved, p);
                }
                closed.push(parent);
                break;
            }
            ParentStep::Finished(p, ev) => {
                closed.push(parent);
                insert_event(conn, in_scope, &ev, token).await?;
                push_moved(moved, p.clone());
                (child, source) = (p, ev);
            }
            ParentStep::Moved(p, ev) => {
                insert_event(conn, in_scope, &ev, token).await?;
                push_moved(moved, p.clone());
                (child, source) = (p, ev);
            }
        }
    }
    Ok(closed)
}

/// The parent rule for one change (`source`) of `child`: bubbles the event into the parent's
/// thread; a `delivering` parent then follows its children (`recompute_parent`: forward to
/// the minimum stage, or `done`); otherwise the last child closing records
/// `children_complete` and moves a `claimed` parent to `review`, or finishes a `claimed`
/// parent Axle created (`auto_parent`, see `auto_finish`). Under the write lock.
pub(super) async fn parent_step(
    conn: &mut SqliteConnection,
    in_scope: &str,
    child: &Task,
    parent: TaskId,
    source: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<ParentStep> {
    let Some(row) = sqlx::query(
        "SELECT status, delivery_stage, project_id, auto_parent, expected_prs FROM tasks WHERE scope_id = ?1
         AND id = ?2",
    )
    .bind(in_scope)
    .bind(parent.to_string())
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(ParentStep::Unchanged);
    };
    if let Some(bubbled) = child_event(child, parent, source) {
        insert_event(conn, in_scope, &bubbled, token).await?;
    }
    let status: TaskStatus = parse_text(row.try_get("status")?)?;
    if status == TaskStatus::Delivering {
        let project = uuid_of(row.try_get("project_id")?)?;
        let moved =
            follow_children(conn, in_scope, parent, project, opt_stage(&row)?, source).await?;
        return Ok(match moved {
            Some((p, ev)) => ParentStep::Moved(p, ev),
            None => ParentStep::Unchanged,
        });
    }
    if !closes_child(source) {
        return Ok(ParentStep::Unchanged);
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks WHERE scope_id = ?1 AND parent_id = ?2
         AND status NOT IN ('done', 'cancelled')",
    )
    .bind(in_scope)
    .bind(parent.to_string())
    .fetch_one(&mut *conn)
    .await?;
    if open > 0 {
        return Ok(ParentStep::Unchanged);
    }
    let status = if status == TaskStatus::Blocked
        && lift_autonomy_block(conn, in_scope, parent, source).await?
    {
        TaskStatus::Claimed
    } else {
        status
    };
    close_parent(conn, in_scope, parent, &row, status, source, token).await
}

/// The tail of the parent rule, once none of `parent`'s children is open: records
/// `children_complete` and moves a `claimed` parent to `review`, or finishes a `claimed`
/// parent Axle created (`auto_parent`, see `auto_finish`). `row` is the parent's row as
/// `parent_step` reads it; `status` its status after any lifted autonomy block.
async fn close_parent(
    conn: &mut SqliteConnection,
    in_scope: &str,
    parent: TaskId,
    row: &SqliteRow,
    status: TaskStatus,
    source: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<ParentStep> {
    if status == TaskStatus::Claimed && row.try_get::<bool, _>("auto_parent")? {
        let project = uuid_of(row.try_get("project_id")?)?;
        let finish = auto_finish(
            &project_stages(conn, in_scope, project).await?,
            own_stage(conn, in_scope, parent).await?,
            pr_of(conn, in_scope, parent).await?.is_some(),
            &child_states(conn, in_scope, parent).await?,
        );
        if !matches!(finish, AutoFinish::Cancelled)
            && let Some(total) = row.try_get::<Option<i64>, _>("expected_prs")?
            && !super::delivery::stack_ready(conn, in_scope, parent, total).await?
        {
            insert_event(
                conn,
                in_scope,
                &children_complete_event(parent, source),
                token,
            )
            .await?;
            return Ok(ParentStep::ChildrenComplete(None));
        }
        if let Some(p) = auto_finish_row(conn, in_scope, parent, finish, source).await? {
            insert_event(
                conn,
                in_scope,
                &children_complete_event(parent, source),
                token,
            )
            .await?;
            return Ok(ParentStep::Finished(
                p,
                auto_finish_event(parent, finish, source),
            ));
        }
        return Ok(ParentStep::Unchanged);
    }
    let updated = match status {
        // Never a `done` row, so `done_at` / `acked_at` need no handling here.
        TaskStatus::Claimed => sqlx::query(concat!(
            "UPDATE tasks SET status = 'review', lease_expires_at = NULL,
                    version = version + 1, updated_at = ?2
              WHERE scope_id = ?1 AND id = ?3
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(ts::enc(source.at))
        .bind(parent.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?,
        TaskStatus::Open | TaskStatus::Planning | TaskStatus::Blocked | TaskStatus::Review => None,
        _ => return Ok(ParentStep::Unchanged),
    };
    insert_event(
        conn,
        in_scope,
        &children_complete_event(parent, source),
        token,
    )
    .await?;
    Ok(ParentStep::ChildrenComplete(updated))
}

/// The parent rule for a `blocked` parent whose children all closed before the rule lifted
/// autonomy's block (the periodic sweep, see `Store::sweep_closed_parents`), at `source`
/// (`parent_sweep_source`): while it is still `blocked` with no open child and its block is
/// autonomy's, lifts the block and moves the parent on as its last child closing would have,
/// up the tree. `None` when it stays.
pub(super) async fn sweep_parent(
    conn: &mut SqliteConnection,
    in_scope: &str,
    parent: TaskId,
    source: &TaskEvent,
    unblock: Option<UnblockRule>,
) -> StoreResult<Option<Transitioned>> {
    let Some(row) = sqlx::query(
        "SELECT status, delivery_stage, project_id, auto_parent, expected_prs FROM tasks WHERE scope_id = ?1
         AND id = ?2 AND status = 'blocked'
         AND NOT EXISTS (SELECT 1 FROM tasks WHERE scope_id = ?1 AND parent_id = ?2
                          AND status NOT IN ('done', 'cancelled'))",
    )
    .bind(in_scope)
    .bind(parent.to_string())
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    if !lift_autonomy_block(conn, in_scope, parent, source).await? {
        return Ok(None);
    }
    let (mut moved, mut closed) = (Vec::new(), vec![parent]);
    let task = match close_parent(
        conn,
        in_scope,
        parent,
        &row,
        TaskStatus::Claimed,
        source,
        None,
    )
    .await?
    {
        ParentStep::ChildrenComplete(Some(p)) => {
            push_moved(&mut moved, p.clone());
            p
        }
        ParentStep::Finished(p, ev) => {
            push_moved(&mut moved, p.clone());
            closed.extend(record_event_into(conn, in_scope, &p, &ev, None, &mut moved).await?);
            p
        }
        // Unreachable: the lift left it `claimed` in this transaction.
        _ => return Ok(None),
    };
    let unblocked = unblock_done(
        conn,
        in_scope,
        &moved,
        source.at,
        source.actor,
        None,
        unblock,
    )
    .await?;
    Ok(Some(Transitioned {
        task,
        children_complete: closed,
        unblocked,
        ancestors: moved,
    }))
}

/// Lifts autonomy's "no progress" block from `parent` once its children are all closed: back
/// to `claimed` with the block detail cleared, so the claimed-parent rule moves it on. Only
/// when its newest `blocked` / `block_updated` event (in `latest_task_events`' order) is
/// autonomy's own block (payload `by: "autonomy"`, which agents cannot set); a block an
/// agent or the human set, or edited since, stays. `true` when lifted.
async fn lift_autonomy_block(
    conn: &mut SqliteConnection,
    in_scope: &str,
    parent: TaskId,
    source: &TaskEvent,
) -> StoreResult<bool> {
    let autonomy: Option<bool> = sqlx::query_scalar(
        "SELECT kind = 'blocked' AND COALESCE(json_extract(payload, '$.by') = 'autonomy', 0)
           FROM task_events
          WHERE scope_id = ?1 AND task_id = ?2 AND kind IN ('blocked', 'block_updated')
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(in_scope)
    .bind(parent.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    if autonomy != Some(true) {
        return Ok(false);
    }
    let lifted = sqlx::query(concat!(
        "UPDATE tasks SET status = 'claimed', ",
        clear_block!(),
        ", version = version + 1, updated_at = ?2
          WHERE scope_id = ?1 AND id = ?3 AND status = 'blocked'"
    ))
    .bind(in_scope)
    .bind(ts::enc(source.at))
    .bind(parent.to_string())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(lifted == 1)
}

/// Moves the `claimed` parent Axle created to where `finish` sends it, at the time of the
/// change `source`: the row as updated (`None` when it is no longer `claimed`). Its lease
/// ends; a `done` one gets `done_at`, a `delivering` one its stage.
async fn auto_finish_row(
    conn: &mut SqliteConnection,
    in_scope: &str,
    parent: TaskId,
    finish: AutoFinish,
    source: &TaskEvent,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "UPDATE tasks
            SET status = ?4, lease_expires_at = NULL,
                done_at = CASE WHEN ?4 = 'done' THEN ?2 ELSE NULL END,
                acked_at = CASE WHEN ?4 = 'done' AND ",
        top_acked!("?3"),
        " THEN ?2 ELSE acked_at END,
                delivery_stage = COALESCE(?5, delivery_stage),
                version = version + 1, updated_at = ?2
          WHERE scope_id = ?1 AND id = ?3 AND status = 'claimed'
          RETURNING ",
        task_cols!()
    ))
    .bind(in_scope)
    .bind(ts::enc(source.at))
    .bind(parent.to_string())
    .bind(finish.status().as_str())
    .bind(finish.stage().map(|s| s.as_str()))
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

/// `recompute_parent` applied to the `delivering` task `parent` (shown at `stage`), for the
/// change `source`: the row as moved and the event recording the move (not yet appended),
/// or `None` when it stays. The own stage is read from `task_stages` (see `ParentState`).
pub(super) async fn follow_children(
    conn: &mut SqliteConnection,
    in_scope: &str,
    parent: TaskId,
    project: ProjectId,
    stage: Option<DeliveryStage>,
    source: &TaskEvent,
) -> StoreResult<Option<(Task, TaskEvent)>> {
    let has_pr = pr_of(conn, in_scope, parent).await?.is_some();
    let state = ParentState {
        stage,
        has_pr,
        own: own_stage(conn, in_scope, parent).await?,
    };
    let stages = project_stages(conn, in_scope, project).await?;
    let children = child_states(conn, in_scope, parent).await?;
    let Some(change) = recompute_parent(&stages, &state, &children) else {
        return Ok(None);
    };
    let query = match change {
        // A done parent keeps the furthest stage it showed or its own PR reached, so a
        // release that closes it is not hidden behind the derived `merged`.
        ParentMove::Done => sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = ?2,
                    acked_at = CASE WHEN ",
            top_acked!("?3"),
            " THEN ?2 ELSE acked_at END,
                    delivery_stage = COALESCE(?4, delivery_stage),
                    version = version + 1, updated_at = ?2
              WHERE scope_id = ?1 AND id = ?3 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(in_scope)
        .bind(ts::enc(source.at))
        .bind(parent.to_string())
        .bind(state.stage.max(state.own).map(|s| s.as_str())),
        ParentMove::Stage(stage) => sqlx::query(PARENT_STAGE_SQL.as_str())
            .bind(in_scope)
            .bind(ts::enc(source.at))
            .bind(parent.to_string())
            .bind(stage.as_str())
            .bind(i64::from(stage.rank())),
    };
    let updated = query
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
    Ok(updated.map(|p| (p, parent_move_event(parent, change, source))))
}

/// The parent rule's forward-only stage move. Binds: scope, at, id, stage, stage rank.
pub(super) static PARENT_STAGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks SET delivery_stage = ?4, version = version + 1, updated_at = ?2
          WHERE scope_id = ?1 AND id = ?3 AND status = 'delivering'
            AND {STAGE_RANK_SQL} < ?5
          RETURNING {}",
        task_cols!()
    )
});

/// The furthest stage the task's own PR reached (its `task_stages` rows).
pub(super) async fn own_stage(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<Option<DeliveryStage>> {
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT stage FROM task_stages WHERE scope_id = ?1 AND task_id = ?2")
            .bind(in_scope)
            .bind(task.to_string())
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows
        .iter()
        .map(|s| parse_text::<DeliveryStage>(s))
        .collect::<StoreResult<Vec<_>>>()?
        .into_iter()
        .max())
}

/// The project's enabled stages (none without a settings row).
pub(super) async fn project_stages(
    conn: &mut SqliteConnection,
    in_scope: &str,
    project: ProjectId,
) -> StoreResult<Vec<DeliveryStage>> {
    let stages: Option<String> = sqlx::query_scalar(
        "SELECT stages FROM project_delivery WHERE scope_id = ?1 AND project_id = ?2",
    )
    .bind(in_scope)
    .bind(project.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    stages.map_or(Ok(Vec::new()), |s| stages_from_json(&s))
}

/// What the parent rule needs of each child of `parent`.
pub(super) async fn child_states(
    conn: &mut SqliteConnection,
    in_scope: &str,
    parent: TaskId,
) -> StoreResult<Vec<ChildState>> {
    sqlx::query("SELECT status, delivery_stage FROM tasks WHERE scope_id = ?1 AND parent_id = ?2")
        .bind(in_scope)
        .bind(parent.to_string())
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(|c| {
            Ok(ChildState {
                status: parse_text(c.try_get("status")?)?,
                stage: opt_stage(c)?,
            })
        })
        .collect()
}

/// The `task_prs` columns `pr_from` reads.
macro_rules! pr_cols {
    () => {
        "task_id, project_id, repo, number, url, linked_by, head_ref, base_ref, head_sha, title,
         state, merged_at, merge_commit_sha, ci_state, ci_failing, checked_at, mergeable,
         review_state, review_comment_cursor, review_cursor, review_rounds,
         linked_at, stacked_on_task, stacked_on_number, restack_sha, default_branch,
         ci_failing_since, closed_at, codex_commits, review_requested_head, review_wanted_head,
         review_cap_reached, review_cap_noted, review_diff_head, review_diff_hash,
         merge_queue_state, merge_queue_position, merge_queue_head, codex_clean_commits,
         review_next_counted"
    };
}

pub(super) fn pr_from(row: &SqliteRow) -> StoreResult<TaskPr> {
    let opt_ts = |col: &str| -> StoreResult<Option<OffsetDateTime>> {
        row.try_get::<Option<&str>, _>(col)?
            .map(ts::dec)
            .transpose()
    };
    Ok(TaskPr {
        task_id: uuid_of(row.try_get("task_id")?)?,
        project_id: uuid_of(row.try_get("project_id")?)?,
        repo: row.try_get("repo")?,
        number: row.try_get("number")?,
        url: row.try_get("url")?,
        linked_by: parse_text(row.try_get("linked_by")?)?,
        head_ref: row.try_get("head_ref")?,
        base_ref: row.try_get("base_ref")?,
        head_sha: row.try_get("head_sha")?,
        title: row.try_get("title")?,
        state: parse_text(row.try_get("state")?)?,
        merged_at: opt_ts("merged_at")?,
        merge_commit_sha: row.try_get("merge_commit_sha")?,
        ci_state: parse_text(row.try_get("ci_state")?)?,
        ci_failing: serde_json::from_str(row.try_get("ci_failing")?)
            .map_err(|e| StoreError::Corrupt(format!("ci_failing: {e}")))?,
        checked_at: opt_ts("checked_at")?,
        mergeable: row.try_get("mergeable")?,
        review_state: parse_text(row.try_get("review_state")?)?,
        review_comment_cursor: row.try_get("review_comment_cursor")?,
        review_cursor: row.try_get("review_cursor")?,
        review_rounds: row.try_get("review_rounds")?,
        review_marks: crate::domain::ReviewMarks {
            codex_commits: crate::domain::ReviewMarks::parse_codex(
                row.try_get::<&str, _>("codex_commits")?,
            ),
            codex_clean_commits: crate::domain::ReviewMarks::parse_codex(
                row.try_get::<&str, _>("codex_clean_commits")?,
            ),
            requested_head: row.try_get("review_requested_head")?,
            wanted_head: row.try_get("review_wanted_head")?,
            cap_reached: row.try_get::<bool, _>("review_cap_reached")?,
            cap_noted: row.try_get::<bool, _>("review_cap_noted")?,
            diff_head: row.try_get("review_diff_head")?,
            diff_hash: row.try_get("review_diff_hash")?,
            next_counted: row.try_get("review_next_counted")?,
        },
        linked_at: ts::dec(row.try_get("linked_at")?)?,
        position: 1,
        of: 1,
        stacked_on: match (
            row.try_get::<Option<&str>, _>("stacked_on_task")?,
            row.try_get::<Option<i64>, _>("stacked_on_number")?,
        ) {
            (Some(t), Some(n)) => Some((uuid_of(t)?, n)),
            _ => None,
        },
        restack_sha: row.try_get("restack_sha")?,
        default_branch: row.try_get("default_branch")?,
        ci_failing_since: opt_ts("ci_failing_since")?,
        closed_at: opt_ts("closed_at")?,
        merge_queue: crate::store::pr_queue_of(
            row.try_get("merge_queue_state")?,
            row.try_get("merge_queue_position")?,
            row.try_get::<Option<String>, _>("merge_queue_head")?
                .as_deref(),
            row.try_get::<Option<String>, _>("head_sha")?.as_deref(),
        ),
    })
}

/// The task's PRs in stack order (see `stack_order`).
pub(super) async fn prs_of(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<Vec<TaskPr>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        pr_cols!(),
        " FROM task_prs WHERE scope_id = ?1 AND task_id = ?2"
    ))
    .bind(in_scope)
    .bind(task.to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(pr_from)
    .collect::<StoreResult<Vec<_>>>()?;
    Ok(crate::store::stack_order(&rows))
}

/// The task's PR as one: the last open of its stack, else the last merged (`current_pr`).
pub(super) async fn pr_of(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<Option<TaskPr>> {
    Ok(crate::store::current_pr(&prs_of(conn, in_scope, task).await?).cloned())
}

pub(super) async fn task_locked(
    conn: &mut SqliteConnection,
    in_scope: &str,
    id: TaskId,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks WHERE scope_id = ?1 AND id = ?2"
    ))
    .bind(in_scope)
    .bind(id.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

/// Project / task messages (alias `m`) due to `?2` (agent, or NULL for the human) that it has
/// no row for yet, in scope `?1`: broadcasts to its home project after its cursor, and posts
/// in threads of tasks it owns or created. Never its own mail. The caller filters `m` itself.
/// For the human this is always empty: `insert_message` writes its row for an agent's post in
/// a thread of a task it created at send time, so its reads never use this rule.
/// A row of an agent folded into `?2` counts as
/// its row: a fold moves task ownership and creation to the survivor, and a post the folded
/// agent already acked must not come back unread. A delivery that was separately due to the
/// survivor is not hidden: the merge gives it its own row before the fold.
/// Threads of closed tasks count only after the agent's task-mail watermark (see
/// `store::TASK_MAIL_SLACK`); live tasks' threads in full.
/// `pending_messages!(unbounded)` ignores the watermark (every closed-task post counts).
macro_rules! pending_messages {
    () => {
        pending_messages!(
            "COALESCE((SELECT a.task_mail_seq FROM agents a WHERE a.scope_id = ?1 AND a.id = ?2), 0)"
        )
    };
    (unbounded) => {
        pending_messages!("0")
    };
    ($wm:literal) => {
        concat!(
        "m.from_agent_id IS NOT ?2
         AND ((m.to_kind = 'project'
               AND EXISTS (SELECT 1 FROM agent_cursors c
                           WHERE c.scope_id = ?1 AND c.agent_id = ?2
                             AND c.project_id = m.to_id
                             AND m.seq > c.acked_seq))
              OR (m.to_kind = 'task'
                  AND EXISTS (SELECT 1 FROM tasks t
                              WHERE t.scope_id = ?1 AND t.id = m.task_id
                                AND (t.owner_agent_id = ?2 OR t.created_by_agent_id IS ?2)
                                AND (t.status NOT IN ('done', 'cancelled')
                                     OR m.seq > ",
        $wm,
        "))))
         AND NOT EXISTS (SELECT 1 FROM message_recipients r
                         WHERE r.scope_id = ?1 AND r.message_id = m.id
                           AND r.recipient_session_id IS NULL
                           AND (r.recipient_agent_id IS ?2
                                OR r.recipient_agent_id IN
                                   (SELECT f.id FROM agents f
                                     WHERE f.scope_id = ?1 AND f.merged_into = ?2)))"
        )
    };
}

pub(super) async fn insert_message(
    conn: &mut SqliteConnection,
    in_scope: &str,
    m: &Message,
    token: Option<TokenId>,
) -> StoreResult<Message> {
    let token = crate::store::token_for(m.from, token);
    let live = live_message(&mut *conn, in_scope, m).await?;
    let m = &live;
    let (from_agent, from_session) = m.from.ids();
    let (to_kind, to_id) = m.to.columns();
    sqlx::query(
        "INSERT INTO messages
             (scope_id, id, project_id, from_agent_id, from_session_id, token_id, to_kind, to_id,
              task_id,
              subject, body, importance, reply_to, created_at, kind, options)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
    )
    .bind(in_scope)
    .bind(m.id.to_string())
    .bind(m.project_id.map(|p| p.to_string()))
    .bind(from_agent.map(|a| a.to_string()))
    .bind(from_session.map(|s| s.to_string()))
    .bind(token.map(|t| t.to_string()))
    .bind(to_kind)
    .bind(to_id.map(|i| i.to_string()))
    .bind(m.task_id.map(|t| t.to_string()))
    .bind(&m.subject)
    .bind(&m.body)
    .bind(m.importance.as_str())
    .bind(m.reply_to.map(|r| r.to_string()))
    .bind(ts::enc(m.created_at))
    .bind(m.kind.as_str())
    .bind(options_to(&m.options))
    .execute(&mut *conn)
    .await?;
    if let Some((agent, session)) = send_time_recipient(&m.to) {
        sqlx::query(
            "INSERT INTO message_recipients (scope_id, message_id, recipient_agent_id,
                                             recipient_session_id)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(in_scope)
        .bind(m.id.to_string())
        .bind(agent.map(|a| a.to_string()))
        .bind(session.map(|s| s.to_string()))
        .execute(&mut *conn)
        .await?;
    }
    let agent_post = from_agent.is_some() && matches!(m.to, Address::Task(_));
    if let Some(task) = m.task_id.filter(|_| agent_post) {
        // An agent's post in a thread of a task the human created is due to the human: its
        // row is written now, so the human's reads never look for posts without one.
        sqlx::query(
            "INSERT INTO message_recipients (scope_id, message_id)
             SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM tasks t
                                          WHERE t.scope_id = ?1 AND t.id = ?3
                                            AND t.created_by_agent_id IS NULL)",
        )
        .bind(in_scope)
        .bind(m.id.to_string())
        .bind(task.to_string())
        .execute(&mut *conn)
        .await?;
    }
    Ok(live)
}

/// `materialize` for the agent `agent`, then moves its task-mail watermark up to
/// `store::TASK_MAIL_SLACK` behind the newest task message seen before the insert.
pub(super) async fn materialize_for(
    conn: &mut SqliteConnection,
    in_scope: &str,
    agent: Option<&str>,
) -> StoreResult<()> {
    let newest: Option<i64> = match agent {
        Some(_) => {
            sqlx::query_scalar(
                "SELECT MAX(seq) FROM messages WHERE scope_id = ?1 AND to_kind = 'task'",
            )
            .bind(in_scope)
            .fetch_one(&mut *conn)
            .await?
        }
        None => None,
    };
    sqlx::query(concat!(
        "INSERT INTO message_recipients (scope_id, message_id, recipient_agent_id)
         SELECT m.scope_id, m.id, ?2 FROM messages m WHERE m.scope_id = ?1 AND ",
        pending_messages!(),
        " ON CONFLICT DO NOTHING"
    ))
    .bind(in_scope)
    .bind(agent)
    .execute(&mut *conn)
    .await?;
    if let (Some(agent), Some(newest)) = (agent, newest) {
        sqlx::query(
            "UPDATE agents SET task_mail_seq = ?3
              WHERE scope_id = ?1 AND id = ?2 AND task_mail_seq < ?3",
        )
        .bind(in_scope)
        .bind(agent)
        .bind(newest - crate::store::TASK_MAIL_SLACK)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Whether `task` may wait on `target` until it reaches `until` (see `BlockWrite`): the
/// target exists, is not closed, and does not already satisfy `until` (`link_satisfied!`:
/// the wait would never be cleared), is
/// neither the task nor one of its ancestors, and the chain of tasks the target depends on
/// (the tasks blocked tasks wait on and `blocked-by` blockers, transitively) never reaches
/// `task`: either kind of edge closing a cycle would deadlock both.
pub(super) async fn wait_allowed(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    target: TaskId,
    until: DependUntil,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM tasks bt WHERE bt.scope_id = ?1 AND bt.id = ?2
                                                 AND NOT ",
        link_satisfied!("?4"),
        ")
            AND ?2 <> ?3
            AND ?2 NOT IN (WITH RECURSIVE anc(id) AS (
                               SELECT parent_id FROM tasks WHERE scope_id = ?1 AND id = ?3
                                 AND parent_id IS NOT NULL
                               UNION
                               SELECT t.parent_id FROM tasks t JOIN anc ON t.id = anc.id
                                WHERE t.scope_id = ?1 AND t.parent_id IS NOT NULL)
                           SELECT id FROM anc)
            AND ?3 NOT IN (WITH RECURSIVE edges(src, dst) AS (
                               SELECT id, waiting_task_id FROM tasks
                                WHERE scope_id = ?1 AND status = 'blocked'
                                  AND waiting_kind = 'task' AND waiting_task_id IS NOT NULL
                               UNION ALL
                               SELECT task_id, target_id FROM task_links
                                WHERE scope_id = ?1 AND kind = 'blocked-by'),
                           chain(id) AS (
                               SELECT ?2
                               UNION
                               SELECT edges.dst FROM chain JOIN edges ON edges.src = chain.id)
                           SELECT id FROM chain)"
    ))
    .bind(in_scope)
    .bind(target.to_string())
    .bind(task.to_string())
    .bind(until.as_str())
    .fetch_one(&mut *conn)
    .await?)
}

/// `done` just became done or cancelled, or reached a stage (see `reached`): applies `rule` to every
/// blocked task waiting on it whose `waiting_until` it now satisfies (`link_satisfied!`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn unblock_waiting(
    conn: &mut SqliteConnection,
    in_scope: &str,
    done: &Task,
    reached: Reached,
    detail: &ReachedDetail,
    now: OffsetDateTime,
    actor: Actor,
    token: Option<TokenId>,
    rule: UnblockRule,
) -> StoreResult<Vec<Unblocked>> {
    let waiting: Vec<Task> = sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
         WHERE scope_id = ?1 AND status = 'blocked' AND waiting_kind = 'task'
           AND waiting_task_id = ?2
           AND EXISTS (SELECT 1 FROM tasks bt
                        WHERE bt.scope_id = ?1 AND bt.id = ?2
                          AND ",
        link_satisfied!("tasks.waiting_until"),
        ")
         ORDER BY created_at, id"
    ))
    .bind(in_scope)
    .bind(done.id.to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let at = ts::enc(now);
    let mut out = Vec::with_capacity(waiting.len());
    for dep in waiting {
        // The holder: the owner's session if it is live, else the newest live session of the
        // same agent, one with a wake channel first (as `adopt_task` picks); none reopens it.
        let holder: Option<String> = match (dep.owner_agent_id, dep.owner_session_id) {
            (Some(agent), Some(s)) => {
                sqlx::query_scalar(
                    "SELECT id FROM sessions
                      WHERE scope_id = ?1 AND agent_id = ?2 AND last_heartbeat_at >= ?3
                      ORDER BY id = ?4 DESC, wake_channel = 'none', last_heartbeat_at DESC, id
                      LIMIT 1",
                )
                .bind(in_scope)
                .bind(agent.to_string())
                .bind(ts::enc(rule.live_since))
                .bind(s.to_string())
                .fetch_optional(&mut *conn)
                .await?
            }
            _ => None,
        };
        let live = holder.is_some();
        let row = if let Some(holder) = holder {
            sqlx::query(concat!(
                "UPDATE tasks SET status = 'claimed', owner_session_id = ?5, lease_expires_at = ?2, ",
                clear_block!(),
                ", version = version + 1, updated_at = ?3
                 WHERE scope_id = ?1 AND id = ?4 AND status = 'blocked' RETURNING ",
                task_cols!()
            ))
            .bind(in_scope)
            .bind(ts::enc(now + dep.lease_ttl.unwrap_or(rule.default_ttl)))
            .bind(&at)
            .bind(dep.id.to_string())
            .bind(holder)
            .fetch_optional(&mut *conn)
            .await?
        } else {
            // An approved plan survives the reopen: the next claim goes straight to work.
            sqlx::query(concat!(
                "UPDATE tasks SET status = 'open', owner_session_id = NULL, owner_agent_id = NULL,
                        lease_expires_at = NULL,
                        plan_state = CASE WHEN plan_state = 'approved' THEN 'approved'
                                          ELSE 'none' END, ",
                clear_block!(),
                ", version = version + 1, updated_at = ?2
                 WHERE scope_id = ?1 AND id = ?3 AND status = 'blocked' RETURNING ",
                task_cols!()
            ))
            .bind(in_scope)
            .bind(&at)
            .bind(dep.id.to_string())
            .fetch_optional(&mut *conn)
            .await?
        };
        let Some(row) = row else { continue };
        let task = task_from(&row)?;
        // Moved to another live session of its agent: its deferred wakes follow it, as
        // `adopt_orphaned` moves them (one the holder already has for it is kept).
        if let (Some(from), Some(to)) = (dep.owner_session_id, task.owner_session_id)
            && from != to
        {
            sqlx::query(
                "UPDATE pending_wakes SET session_id = ?3
                  WHERE scope_id = ?1 AND session_id = ?2 AND task_id = ?4
                    AND NOT EXISTS (SELECT 1 FROM pending_wakes o
                                     WHERE o.scope_id = ?1 AND o.session_id = ?3
                                       AND o.task_id = ?4)",
            )
            .bind(in_scope)
            .bind(from.to_string())
            .bind(to.to_string())
            .bind(task.id.to_string())
            .execute(&mut *conn)
            .await?;
            sqlx::query(
                "DELETE FROM pending_wakes WHERE scope_id = ?1 AND session_id = ?2 AND task_id = ?3",
            )
            .bind(in_scope)
            .bind(from.to_string())
            .bind(task.id.to_string())
            .execute(&mut *conn)
            .await?;
        }
        // `task` came back with its block cleared: the wait's `until` is on `dep`.
        let (event, note) = unblocked_records(&dep, done, reached, detail, !live, actor, now);
        record_event(conn, in_scope, &task, &event, token).await?;
        let noticed = issue_notice(
            conn,
            in_scope,
            task.id,
            done.id,
            reached,
            NoticeKind::Unblock,
            detail,
            now,
        )
        .await?;
        if noticed {
            insert_message(conn, in_scope, &note, token).await?;
        }
        out.push(Unblocked {
            task,
            note,
            dependencies: false,
            reached: detail.clone(),
            blocker: done.id,
            stage: reached,
            kind: NoticeKind::Unblock,
            noticed,
        });
    }
    Ok(out)
}

/// The unsatisfied blockers of `task` (`blockers_clear!` as a list), oldest first. Binds:
/// scope, task.
const UNSATISFIED_SQL: &str = concat!(
    "SELECT bt.id, bt.title FROM task_links bl
       JOIN tasks bt ON bt.scope_id = ?1 AND bt.id = bl.target_id
      WHERE bl.scope_id = ?1 AND bl.task_id = ?2 AND bl.kind = 'blocked-by' AND NOT ",
    link_satisfied!("bl.until_stage"),
    " ORDER BY bt.created_at, bt.id"
);

/// The unsatisfied blockers of `task` on `conn`.
pub(super) async fn unsatisfied_in(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
) -> StoreResult<Vec<Blocker>> {
    sqlx::query(UNSATISFIED_SQL)
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(|row| {
            Ok(Blocker {
                id: uuid_of(&row.try_get::<String, _>("id")?)?,
                title: row.try_get("title")?,
            })
        })
        .collect()
}

/// `blocker` is satisfied (`reached`): every open task it blocks that has no unsatisfied
/// blocker left gets an `unblocked` event and a note in its thread, once per gating. The
/// event records the `blocked-by` links the release covers (`gating`: each link's blocker and
/// `created_at`, read under the write lock); a task with a release that covers every link it
/// has now is skipped. So a blocker merged and then done, or a second blocker finishing after
/// the release, releases nothing more, while a link added after the release (in a later
/// transaction, whatever time its request was stamped with) is not covered: its blocker's
/// satisfaction releases the task again.
#[allow(clippy::too_many_arguments)]
async fn release_dependents(
    conn: &mut SqliteConnection,
    in_scope: &str,
    blocker: &Task,
    reached: Reached,
    detail: &ReachedDetail,
    now: OffsetDateTime,
    actor: Actor,
    token: Option<TokenId>,
) -> StoreResult<Vec<Unblocked>> {
    let free: Vec<Task> = sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
         WHERE scope_id = ?1 AND status = 'open'
           AND EXISTS (SELECT 1 FROM task_links l
                        WHERE l.scope_id = ?1 AND l.task_id = tasks.id AND l.target_id = ?2
                          AND l.kind = 'blocked-by')
           AND NOT EXISTS (SELECT 1 FROM task_events e
                            WHERE e.scope_id = ?1 AND e.task_id = tasks.id
                              AND e.kind = 'unblocked'
                              AND json_type(e.payload, '$.gating') = 'array'
                              AND NOT EXISTS (
                                  SELECT 1 FROM task_links g
                                   WHERE g.scope_id = ?1 AND g.task_id = tasks.id
                                     AND g.kind = 'blocked-by'
                                     AND NOT EXISTS (
                                         SELECT 1 FROM json_each(e.payload, '$.gating') j
                                          WHERE json_extract(j.value, '$.id') = g.target_id
                                            AND json_extract(j.value, '$.at') = g.created_at)))
           AND ",
        blockers_clear!(),
        " ORDER BY created_at, id"
    ))
    .bind(in_scope)
    .bind(blocker.id.to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let mut out = Vec::with_capacity(free.len());
    for task in free {
        let (mut event, note) = released_records(&task, blocker, reached, detail, actor, now);
        // The links this release covers, as they stand under the write lock.
        let gating: String = sqlx::query_scalar(
            "SELECT json_group_array(json_object('id', target_id, 'at', created_at))
               FROM task_links WHERE scope_id = ?1 AND task_id = ?2 AND kind = 'blocked-by'",
        )
        .bind(in_scope)
        .bind(task.id.to_string())
        .fetch_one(&mut *conn)
        .await?;
        let gating: serde_json::Value = serde_json::from_str(&gating)
            .map_err(|e| StoreError::Corrupt(format!("gating links: {e}")))?;
        if let Some(p) = event.payload.as_mut() {
            p["gating"] = gating;
        }
        insert_event(conn, in_scope, &event, token).await?;
        let noticed = issue_notice(
            conn,
            in_scope,
            task.id,
            blocker.id,
            reached,
            NoticeKind::Unblock,
            detail,
            now,
        )
        .await?;
        if noticed {
            insert_message(conn, in_scope, &note, token).await?;
        }
        out.push(Unblocked {
            task,
            note,
            dependencies: true,
            reached: detail.clone(),
            blocker: blocker.id,
            stage: reached,
            kind: NoticeKind::Unblock,
            noticed,
        });
    }
    Ok(out)
}

/// For each task in `tasks` (the tasks one write finished, cancelled or moved to a stage)
/// that is now done, cancelled or at `merged` or later (`Reached::of`): applies `rule` (when
/// given) to the tasks waiting on it whose `until` it now meets, and
/// releases the open tasks it was the last unsatisfied blocker of (`release_dependents`).
/// Each dependent's `until` is checked in SQL, so a stage move past `merged` frees exactly
/// the dependencies waiting for that stage. Others are skipped.
pub(super) async fn unblock_done(
    conn: &mut SqliteConnection,
    in_scope: &str,
    tasks: &[Task],
    now: OffsetDateTime,
    actor: Actor,
    token: Option<TokenId>,
    rule: Option<UnblockRule>,
) -> StoreResult<Vec<Unblocked>> {
    let mut out = Vec::new();
    let mut seen: Vec<TaskId> = Vec::with_capacity(tasks.len());
    for t in tasks {
        if seen.contains(&t.id) {
            continue;
        }
        seen.push(t.id);
        let own = own_stage(&mut *conn, in_scope, t.id).await?;
        let Some(reached) = Reached::of(t, own) else {
            continue;
        };
        let detail = reached_detail(&mut *conn, in_scope, t, own).await?;
        if let Some(rule) = rule {
            out.extend(
                unblock_waiting(
                    &mut *conn, in_scope, t, reached, &detail, now, actor, token, rule,
                )
                .await?,
            );
        }
        out.extend(
            release_dependents(&mut *conn, in_scope, t, reached, &detail, now, actor, token)
                .await?,
        );
        out.extend(tell_related(&mut *conn, in_scope, t, reached, &detail, now, token).await?);
    }
    Ok(out)
}

/// Records the notice `(dependent, blocker, reached, kind)` in the ledger, in the caller's
/// transaction. `true` when this call inserted it: the caller then writes the note. A notice
/// issued before (a replayed stage move, or a racing one that committed first) is left as it
/// is, and `false` tells the caller not to write the note again.
#[allow(clippy::too_many_arguments)]
pub(super) async fn issue_notice(
    conn: &mut SqliteConnection,
    in_scope: &str,
    dependent: TaskId,
    blocker: TaskId,
    reached: Reached,
    kind: NoticeKind,
    detail: &ReachedDetail,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO dependency_notices
                (scope_id, dependent_id, blocker_id, stage, kind, version, url, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (scope_id, dependent_id, blocker_id, stage, kind) DO NOTHING",
    )
    .bind(in_scope)
    .bind(dependent.to_string())
    .bind(blocker.to_string())
    .bind(reached.as_str())
    .bind(kind.as_str())
    .bind(detail.version.as_deref())
    .bind(detail.url.as_deref())
    .bind(ts::enc(now))
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// `blocker` reached `reached`: every task linked to it by `relates` or `follow-up` (either
/// direction) that is not done or cancelled gets one FYI note in its thread, once per stage
/// (the ledger's `fyi` rows). The tasks are not changed and nobody is woken.
async fn tell_related(
    conn: &mut SqliteConnection,
    in_scope: &str,
    blocker: &Task,
    reached: Reached,
    detail: &ReachedDetail,
    now: OffsetDateTime,
    token: Option<TokenId>,
) -> StoreResult<Vec<Unblocked>> {
    let related: Vec<Task> = sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
         WHERE scope_id = ?1 AND id <> ?2 AND status NOT IN ('done', 'cancelled')
           AND id IN (SELECT target_id FROM task_links
                       WHERE scope_id = ?1 AND task_id = ?2 AND kind IN ('relates', 'follow-up')
                      UNION
                      SELECT task_id FROM task_links
                       WHERE scope_id = ?1 AND target_id = ?2
                         AND kind IN ('relates', 'follow-up'))
         ORDER BY created_at, id"
    ))
    .bind(in_scope)
    .bind(blocker.id.to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let mut out = Vec::new();
    for task in related {
        if !issue_notice(
            conn,
            in_scope,
            task.id,
            blocker.id,
            reached,
            NoticeKind::Fyi,
            detail,
            now,
        )
        .await?
        {
            continue;
        }
        let note = fyi_message(&task, blocker, reached, detail, now);
        insert_message(conn, in_scope, &note, token).await?;
        out.push(Unblocked {
            task,
            note,
            dependencies: false,
            reached: detail.clone(),
            blocker: blocker.id,
            stage: reached,
            kind: NoticeKind::Fyi,
            noticed: true,
        });
    }
    Ok(out)
}

/// What `task` reached (its furthest own stage `own`), with that stage's stored detail
/// (version, URL) and its project's key, for its dependents' notes.
async fn reached_detail(
    conn: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
    own: Option<DeliveryStage>,
) -> StoreResult<ReachedDetail> {
    let detail: Option<String> = match own {
        Some(stage) => sqlx::query_scalar(
            "SELECT detail FROM task_stages WHERE scope_id = ?1 AND task_id = ?2 AND stage = ?3",
        )
        .bind(in_scope)
        .bind(task.id.to_string())
        .bind(stage.as_str())
        .fetch_optional(&mut *conn)
        .await?
        .flatten(),
        None => None,
    };
    let detail = detail.and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok());
    let project: String =
        sqlx::query_scalar("SELECT key FROM projects WHERE scope_id = ?1 AND id = ?2")
            .bind(in_scope)
            .bind(task.project_id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_default();
    Ok(ReachedDetail::new(own, detail.as_ref(), project))
}

/// Session columns (alias `s`) as a literal, so queries stay static SQL.
macro_rules! session_cols {
    () => {
        "s.id, s.agent_id, s.token_id, s.started_at, s.last_heartbeat_at, s.last_tool_call_at,
         s.turn_state, s.turn_state_at, s.wake_channel, s.wake_task_id, s.wake_until,
         s.last_woken_at, s.run_id, s.bundle_rev, s.account_name"
    };
}

/// The session aliased `s` is empty (`store::sessions`): nothing durable points at it. Shared
/// by the session prune's hide and purge.
macro_rules! empty_session {
    () => {
        "NOT EXISTS (SELECT 1 FROM tasks t
                      WHERE t.scope_id = ?1 AND (t.owner_session_id = s.id OR t.created_by_session_id = s.id))
         AND NOT EXISTS (SELECT 1 FROM task_events e WHERE e.scope_id = ?1 AND (e.actor_session_id = s.id))
         AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.scope_id = ?1 AND (m.from_session_id = s.id))
         AND NOT EXISTS (SELECT 1 FROM message_recipients r
                          WHERE r.scope_id = ?1 AND (r.recipient_session_id = s.id OR r.acked_by_session_id = s.id))
         AND NOT EXISTS (SELECT 1 FROM delegations d WHERE d.scope_id = ?1 AND (d.session_id = s.id))
         AND NOT EXISTS (SELECT 1 FROM session_handoffs h
                          WHERE h.scope_id = ?1 AND (h.session_id = s.id OR h.to_session_id = s.id))
         AND NOT EXISTS (SELECT 1 FROM pending_wakes p WHERE p.scope_id = ?1 AND (p.session_id = s.id))
         AND NOT EXISTS (SELECT 1 FROM task_workspaces w WHERE w.scope_id = ?1 AND (w.pin_session = s.id))
         AND NOT EXISTS (SELECT 1 FROM fleet_runs fr WHERE fr.scope_id = ?1 AND (fr.session_id = s.id))"
    };
}

/// The guarded state change behind `Store::transition_task`, inside the caller's
/// transaction (which commits it, also when the guard did not match).
pub(super) async fn transition_in(
    conn: &mut SqliteConnection,
    in_scope: &str,
    req: &TransitionRequest,
    stage: Option<DeliveryStage>,
) -> StoreResult<Option<Transitioned>> {
    let from = format!(
        ",{},",
        req.from
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",")
    );
    let (keep_lease, lease) = match req.lease {
        LeaseUpdate::Keep => (true, None),
        LeaseUpdate::Clear => (false, None),
        LeaseUpdate::Set(t) => (false, Some(ts::enc(t))),
    };
    let owner = req.owner.map(|s| s.to_string());
    let plan_from = req.plan_from.as_ref().map(|states| {
        format!(
            ",{},",
            states
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(",")
        )
    });
    let block = req.block.clone().unwrap_or_default();
    let set_waiting = block.waiting_on.is_some();
    let waiting = block.waiting_on.as_ref();
    let until = block.until.unwrap_or(DependUntil::Merged);
    if let Some(target) = waiting.and_then(|w| w.task())
        && !wait_allowed(conn, in_scope, req.task, target, until).await?
    {
        return Ok(None);
    }
    // The values an update replaces, read under the write lock.
    let mut event = req.event.clone();
    if block.record_previous {
        let previous = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE scope_id = ?1 AND id = ?2"
        ))
        .bind(in_scope)
        .bind(req.task.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?
        .and_then(|t| t.block);
        event.payload = Some(block_previous_payload(
            event.payload.as_ref(),
            previous.as_ref(),
        ));
    }
    let to = req.to.map(|s| s.as_str());
    let updated = sqlx::query(concat!(
        "UPDATE tasks
            SET status = COALESCE(?2, status),
                plan_state = CASE WHEN ?3 = 'none' AND plan_state = 'approved' THEN plan_state
                                  ELSE COALESCE(?3, plan_state) END,
                sanctioned = COALESCE(?4, sanctioned),
                lease_expires_at = CASE WHEN ?5 THEN lease_expires_at ELSE ?6 END,
                owner_session_id = CASE WHEN ?7 THEN NULL ELSE owner_session_id END,
                owner_agent_id = CASE WHEN ?8 THEN NULL ELSE owner_agent_id END,
                done_at = CASE WHEN COALESCE(?9, status) = 'done' AND status <> 'done' THEN ?10
                               WHEN COALESCE(?11, status) = 'done' THEN done_at
                               ELSE NULL END,
                acked_at = CASE WHEN COALESCE(?12, status) <> 'done' THEN NULL
                                WHEN status <> 'done' AND ",
        top_acked!("?30"),
        " THEN ?29
                                ELSE acked_at END,
                block_reason = CASE WHEN COALESCE(?13, status) <> 'blocked' THEN NULL
                                    ELSE COALESCE(?14, block_reason) END,
                blocked_at = CASE WHEN COALESCE(?15, status) <> 'blocked' THEN NULL
                                  WHEN status <> 'blocked' THEN ?16
                                  ELSE blocked_at END,
                waiting_kind = CASE WHEN COALESCE(?17, status) <> 'blocked' THEN NULL
                                    WHEN ?18 THEN ?19 ELSE waiting_kind END,
                waiting_task_id = CASE WHEN COALESCE(?20, status) <> 'blocked' THEN NULL
                                       WHEN ?21 THEN ?22 ELSE waiting_task_id END,
                waiting_text = CASE WHEN COALESCE(?23, status) <> 'blocked' THEN NULL
                                    WHEN ?24 THEN ?25 ELSE waiting_text END,
                waiting_until = CASE WHEN COALESCE(?40, status) <> 'blocked' THEN NULL
                                     WHEN ?41 THEN ?42 ELSE waiting_until END,
                unblock_text = CASE WHEN COALESCE(?26, status) <> 'blocked' THEN NULL
                                    ELSE COALESCE(?27, unblock_text) END,
                block_ask = CASE WHEN COALESCE(?2, status) <> 'blocked' OR (?18 AND ?19 <> 'human') THEN NULL
                                 WHEN ?44 THEN ?45 ELSE block_ask END,
                block_options = CASE WHEN COALESCE(?2, status) <> 'blocked' OR (?18 AND ?19 <> 'human') THEN '[]'
                                     WHEN ?44 THEN ?46 ELSE block_options END,
                block_question_revision = CASE WHEN ?44 THEN MAX(block_question_revision + 1, ?47) ELSE block_question_revision END,
                block_question_at = CASE WHEN COALESCE(?2, status) <> 'blocked' OR (?18 AND ?19 <> 'human') THEN NULL
                                         WHEN ?44 THEN ?48 ELSE block_question_at END,
                delivery_stage = COALESCE(?28, delivery_stage),
                plan_only = COALESCE(?43, plan_only),
                version = version + 1, updated_at = ?29
          WHERE scope_id = ?1 AND id = ?30
            AND NOT (COALESCE(?43, plan_only) = 1 AND COALESCE(?2, status) = 'claimed')
            AND (COALESCE(?2, status) <> 'backlog' OR status = 'backlog'
                 OR NOT EXISTS (SELECT 1 FROM tasks c
                                 WHERE c.scope_id = ?1 AND c.parent_id = tasks.id
                                   AND c.status NOT IN ('backlog', 'done', 'cancelled')))
            AND instr(?31, ',' || status || ',') > 0
            AND (?32 IS NULL OR instr(?33, ',' || plan_state || ',') > 0)
            AND (?34 IS NULL OR owner_session_id = ?35)
            AND (?36 IS NULL
                 OR ?37 = (SELECT p.id FROM messages p
                          WHERE p.scope_id = ?1 AND p.task_id = tasks.id AND p.kind = 'plan'
                          ORDER BY p.seq DESC LIMIT 1))
            AND (?38 IS NULL OR version = ?39)
            AND (?49 IS NULL OR lease_epoch = ?49)
          RETURNING ",
        task_cols!()
    ))
    .bind(in_scope)
    .bind(req.to.map(|s| s.as_str()))
    .bind(req.plan_to.map(|s| s.as_str()))
    .bind(req.sanctioned)
    .bind(keep_lease)
    .bind(lease)
    .bind(req.clear_owner)
    .bind(req.clear_owner)
    .bind(req.to.map(|s| s.as_str()))
    .bind(ts::enc(req.now))
    .bind(req.to.map(|s| s.as_str()))
    .bind(req.to.map(|s| s.as_str()))
    .bind(to)
    .bind(&block.reason)
    .bind(to)
    .bind(ts::enc(req.now))
    .bind(to)
    .bind(set_waiting)
    .bind(waiting.map(|w| w.kind()))
    .bind(to)
    .bind(set_waiting)
    .bind(waiting.and_then(|w| w.task()).map(|t| t.to_string()))
    .bind(to)
    .bind(set_waiting)
    .bind(waiting.and_then(|w| w.text()))
    .bind(to)
    .bind(&block.unblock)
    .bind(stage.map(|st| st.as_str()))
    .bind(ts::enc(req.now))
    .bind(req.task.to_string())
    .bind(from)
    .bind(&plan_from)
    .bind(&plan_from)
    .bind(&owner)
    .bind(&owner)
    .bind(req.latest_plan.map(|m| m.to_string()))
    .bind(req.latest_plan.map(|m| m.to_string()))
    .bind(req.version)
    .bind(req.version)
    .bind(to)
    .bind(set_waiting)
    .bind(waiting.and_then(|w| w.task()).map(|_| until.as_str()))
    .bind(req.plan_only)
    .bind(block.question_revision.is_some())
    .bind(&block.ask)
    .bind(
        block
            .options
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| StoreError::Corrupt(e.to_string()))?
            .unwrap_or_else(|| "[]".into()),
    )
    .bind(block.question_revision)
    .bind(block.question_since.map(ts::enc))
    .bind(req.lease_epoch)
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()?;
    let Some(task) = updated else {
        return Ok(None);
    };
    let mut moved = Vec::new();
    let children_complete =
        record_event_into(conn, in_scope, &task, &event, req.token, &mut moved).await?;
    if req.archive_plans {
        sqlx::query(
            "UPDATE message_recipients
                SET acked_at = ?2, delivered_at = COALESCE(delivered_at, ?2)
              WHERE scope_id = ?1 AND recipient_agent_id IS NULL AND recipient_session_id IS NULL
                AND acked_at IS NULL
                AND message_id IN (SELECT id FROM messages
                                    WHERE scope_id = ?1 AND task_id = ?3 AND kind = 'plan')",
        )
        .bind(in_scope)
        .bind(ts::enc(req.now))
        .bind(req.task.to_string())
        .execute(&mut *conn)
        .await?;
    }
    // A new plan version settles its submitter's open quick-reply questions on the task.
    if let Some(m) = req.message.as_ref().filter(|m| m.kind == MessageKind::Plan)
        && let Actor::Agent(agent, _) = m.from
    {
        sqlx::query(
            "UPDATE message_recipients
                SET acked_at = ?2, delivered_at = COALESCE(delivered_at, ?2),
                    settled_note = 'Settled by plan version ' || (
                        SELECT COUNT(*) + 1 FROM messages
                         WHERE scope_id = ?1 AND task_id = ?3 AND kind = 'plan')
              WHERE scope_id = ?1 AND recipient_agent_id IS NULL AND recipient_session_id IS NULL
                AND acked_at IS NULL
                AND message_id IN (SELECT id FROM messages
                                    WHERE scope_id = ?1 AND task_id = ?3 AND kind = 'message'
                                      AND to_kind = 'human' AND from_agent_id = ?4
                                      AND options IS NOT NULL)",
        )
        .bind(in_scope)
        .bind(ts::enc(req.now))
        .bind(req.task.to_string())
        .bind(agent.to_string())
        .execute(&mut *conn)
        .await?;
    }
    // The human wins over a fleet run: closing or releasing the task ends its live run.
    if req.end_live_run {
        super::fleet::cancel_task_runs_in(conn, in_scope, req.task, req.now).await?;
    }
    if let Some(message) = &req.message {
        insert_message(conn, in_scope, message, req.token).await?;
    }
    // The task itself only when this transition finished or cancelled it (a cancelled
    // blocker releases what it blocked); then any `delivering` ancestor
    // the parent rule finished.
    let mut finished = Vec::new();
    if (req.to == Some(TaskStatus::Done) && task.status == TaskStatus::Done)
        || (req.to == Some(TaskStatus::Cancelled) && task.status == TaskStatus::Cancelled)
    {
        finished.push(task.clone());
    }
    finished.extend(moved.iter().cloned());
    let unblocked = unblock_done(
        conn,
        in_scope,
        &finished,
        req.now,
        req.event.actor,
        req.token,
        req.unblock,
    )
    .await?;
    Ok(Some(Transitioned {
        task,
        children_complete,
        unblocked,
        ancestors: moved,
    }))
}

/// Inserts the `tasks` row of `task` as given (ids already resolved through merges).
pub(super) async fn insert_task_row(
    tx: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
    token: Option<TokenId>,
) -> StoreResult<()> {
    let token = crate::store::token_for(task.created_by, token);
    let (by_agent, by_session) = task.created_by.ids();
    sqlx::query(
        "INSERT INTO tasks
             (scope_id, id, project_id, parent_id, title, body, status, owner_session_id,
              owner_agent_id, lease_expires_at, lease_epoch, lease_ttl_secs,
              eligible_harness, eligible_host, created_by_agent_id, created_by_session_id,
              token_id, created_at, updated_at, version, requires_plan, plan_state,
              sanctioned, request_depth, origin_task_id, request_chain,
              request_dedupe_key, delivery_stage, priority, rank, size, requirements_json,
              plan_only, docs, expected_prs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                 ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26,
                 ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35)",
    )
    .bind(in_scope)
    .bind(task.id.to_string())
    .bind(task.project_id.to_string())
    .bind(task.parent_id.map(|p| p.to_string()))
    .bind(&task.title)
    .bind(&task.body)
    .bind(task.status.as_str())
    .bind(task.owner_session_id.map(|s| s.to_string()))
    .bind(task.owner_agent_id.map(|a| a.to_string()))
    .bind(task.lease_expires_at.map(ts::enc))
    .bind(task.lease_epoch)
    .bind(task.lease_ttl.map(|d| d.whole_seconds()))
    .bind(&task.eligibility.harness)
    .bind(&task.eligibility.host)
    .bind(by_agent.map(|a| a.to_string()))
    .bind(by_session.map(|s| s.to_string()))
    .bind(token.map(|t| t.to_string()))
    .bind(ts::enc(task.created_at))
    .bind(ts::enc(task.updated_at))
    .bind(task.version)
    .bind(task.requires_plan)
    .bind(task.plan_state.as_str())
    .bind(task.sanctioned)
    .bind(i64::from(task.request_depth))
    .bind(task.origin_task_id.map(|t| t.to_string()))
    .bind(request_chain_json(&task.request_chain))
    .bind(&task.request_dedupe_key)
    .bind(task.delivery_stage.map(|s| s.as_str()))
    .bind(task.priority.as_str())
    .bind(&task.rank)
    .bind(match task.size {
        crate::store::TaskSize::Xs => "XS",
        crate::store::TaskSize::S => "S",
        crate::store::TaskSize::M => "M",
        crate::store::TaskSize::L => "L",
        crate::store::TaskSize::Xl => "XL",
    })
    .bind(
        serde_json::to_string(&task.requirements)
            .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?,
    )
    .bind(task.plan_only)
    .bind(serde_json::Value::from(task.docs.clone()).to_string())
    .bind(task.expected_prs)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Writes a new task's rows (the task, its extra projects, its first event and message)
/// inside the caller's transaction.
pub(super) async fn write_task_rows(
    tx: &mut SqliteConnection,
    in_scope: &str,
    task: &Task,
    extra_projects: &[ProjectId],
    token: Option<TokenId>,
    event: &TaskEvent,
    first_message: &Message,
) -> StoreResult<()> {
    insert_task_row(&mut *tx, in_scope, task, token).await?;
    for project in extra_projects {
        sqlx::query(
            "INSERT INTO task_projects (scope_id, task_id, project_id) VALUES (?1, ?2, ?3)
             ON CONFLICT DO NOTHING",
        )
        .bind(in_scope)
        .bind(task.id.to_string())
        .bind(project.to_string())
        .execute(&mut *tx)
        .await?;
    }
    insert_event(&mut *tx, in_scope, event, token).await?;
    insert_message(&mut *tx, in_scope, first_message, token).await?;
    Ok(())
}

/// Writes `blocked-by` links from the new task `task` to each of `blockers` (validated by the
/// caller: distinct, existing, not `task`), created at `at`. Fails with `TooManyLinks` when
/// a blocker would have more than `MAX_LINKS` links.
pub(super) async fn insert_blocked_by(
    tx: &mut SqliteConnection,
    in_scope: &str,
    task: TaskId,
    blockers: &[(TaskId, DependUntil)],
    at: OffsetDateTime,
) -> StoreResult<()> {
    for (blocker, until) in blockers {
        sqlx::query(
            "INSERT INTO task_links (scope_id, task_id, target_id, kind, created_at, until_stage)
             VALUES (?1, ?2, ?3, 'blocked-by', ?4, ?5)",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .bind(blocker.to_string())
        .bind(ts::enc(at))
        .bind(until.as_str())
        .execute(&mut *tx)
        .await?;
        // The link limit, counted under the write lock (as `relate_tasks` counts it): the
        // caller's check ran without it. The error drops (rolls back) the transaction.
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_links WHERE scope_id = ?1 AND (task_id = ?2
             OR target_id = ?2)",
        )
        .bind(in_scope)
        .bind(blocker.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if n > i64::from(MAX_LINKS) {
            return Err(StoreError::TooManyLinks(*blocker));
        }
    }
    Ok(())
}

/// Inserts a token (server-level) with its key and a grant of `in_scope`, in the caller's
/// transaction.
pub(super) async fn insert_token_row(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: TokenId,
    label: &str,
    hash: &str,
    now: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO tokens (id, label, hash, created_at) /* unscoped: server-level */
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(id.to_string())
    .bind(label)
    .bind(hash)
    .bind(now)
    .execute(&mut *c)
    .await?;
    write_token_scope(c, in_scope, &id.to_string(), hash, true, now).await
}

/// Writes token `id`'s key (when `keyed`: it is not revoked) and its grant of `in_scope`.
pub(super) async fn write_token_scope(
    c: &mut SqliteConnection,
    in_scope: &str,
    id: &str,
    hash: &str,
    keyed: bool,
    granted_at: &str,
) -> StoreResult<()> {
    if keyed {
        put_scope_key(c, in_scope, ScopeKeyKind::Token, hash).await?;
    }
    sqlx::query(
        "INSERT INTO token_grants (token_id, scope_id, granted_at) /* unscoped: grants */
         VALUES (?2, ?1, ?3) ON CONFLICT (token_id, scope_id) DO NOTHING",
    )
    .bind(in_scope)
    .bind(id)
    .bind(granted_at)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Maps `hash` of `kind` to `in_scope` in `scope_keys`, in the caller's transaction.
pub(super) async fn put_scope_key(
    c: &mut SqliteConnection,
    in_scope: &str,
    kind: ScopeKeyKind,
    hash: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO scope_keys (kind, hash, scope_id) /* unscoped: pre-scope lookup */
         VALUES (?2, ?3, ?1)",
    )
    .bind(in_scope)
    .bind(kind.as_str())
    .bind(hash)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Removes the key `hash` of `kind` from `scope_keys`, in the caller's transaction.
pub(super) async fn drop_scope_key(
    c: &mut SqliteConnection,
    kind: ScopeKeyKind,
    hash: &str,
) -> StoreResult<()> {
    sqlx::query(
        "DELETE FROM scope_keys /* unscoped: pre-scope lookup */ WHERE kind = ?1 AND hash = ?2",
    )
    .bind(kind.as_str())
    .bind(hash)
    .execute(&mut *c)
    .await?;
    Ok(())
}
