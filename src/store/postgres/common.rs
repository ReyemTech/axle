//! Helpers more than one area uses: row mappers, column macros, the `live_*` guards, event
//! recording and the shared transition and insert paths.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use std::sync::LazyLock;

use super::scoped_pool::ScopedPool;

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

/// Reads agent columns, optionally prefixed (`a_id`, ...) for joined rows.
pub(super) fn agent_from(row: &PgRow, p: &str) -> StoreResult<Agent> {
    Ok(Agent {
        id: row.try_get::<Uuid, _>(format!("{p}id").as_str())?.into(),
        project_id: row
            .try_get::<Option<Uuid>, _>(format!("{p}project_id").as_str())?
            .map(Into::into),
        host: row.try_get(format!("{p}host").as_str())?,
        harness: row.try_get(format!("{p}harness").as_str())?,
        created_at: row.try_get(format!("{p}created_at").as_str())?,
    })
}

pub(super) fn session_from(row: &PgRow) -> StoreResult<Session> {
    Ok(Session {
        id: row.try_get::<Uuid, _>("id")?.into(),
        agent_id: row.try_get::<Uuid, _>("agent_id")?.into(),
        token_id: row.try_get::<Uuid, _>("token_id")?.into(),
        started_at: row.try_get("started_at")?,
        last_heartbeat_at: row.try_get("last_heartbeat_at")?,
        last_tool_call_at: row.try_get("last_tool_call_at")?,
        turn_state: parse_text(row.try_get("turn_state")?)?,
        turn_state_at: row.try_get("turn_state_at")?,
        wake_channel: parse_text(row.try_get("wake_channel")?)?,
        wake_task_id: opt_id(row, "wake_task_id")?,
        wake_until: row.try_get("wake_until")?,
        last_woken_at: row.try_get("last_woken_at")?,
        run_id: row.try_get("run_id")?,
        bundle_rev: row.try_get("bundle_rev")?,
        account_name: row.try_get("account_name")?,
    })
}

pub(super) fn opt_id<T: From<Uuid>>(row: &PgRow, col: &str) -> StoreResult<Option<T>> {
    Ok(row.try_get::<Option<Uuid>, _>(col)?.map(Into::into))
}

pub(super) fn parse_text<T: std::str::FromStr<Err = String>>(s: &str) -> StoreResult<T> {
    s.parse().map_err(StoreError::Corrupt)
}

pub(super) fn task_from(row: &PgRow) -> StoreResult<Task> {
    Ok(Task {
        id: row.try_get::<Uuid, _>("id")?.into(),
        project_id: row.try_get::<Uuid, _>("project_id")?.into(),
        parent_id: opt_id(row, "parent_id")?,
        title: row.try_get("title")?,
        body: row.try_get("body")?,
        status: parse_text(row.try_get("status")?)?,
        owner_session_id: opt_id(row, "owner_session_id")?,
        owner_agent_id: opt_id(row, "owner_agent_id")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        lease_epoch: row.try_get("lease_epoch")?,
        lease_ttl: row
            .try_get::<Option<i64>, _>("lease_ttl_secs")?
            .map(Duration::seconds),
        eligibility: Eligibility {
            harness: row.try_get("eligible_harness")?,
            host: row.try_get("eligible_host")?,
        },
        created_by: Actor::from_ids(
            opt_id(row, "created_by_agent_id")?,
            opt_id(row, "created_by_session_id")?,
        ),
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        done_at: row.try_get("done_at")?,
        acked_at: row.try_get("acked_at")?,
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
        origin_task_id: opt_id(row, "origin_task_id")?,
        request_chain: {
            let chain: Vec<Uuid> =
                serde_json::from_value(row.try_get::<serde_json::Value, _>("request_chain")?)
                    .map_err(|e| StoreError::Corrupt(format!("request_chain: {e}")))?;
            chain.into_iter().map(Into::into).collect()
        },
        request_dedupe_key: row.try_get("request_dedupe_key")?,
        priority: parse_text(&row.try_get::<String, _>("priority")?)?,
        rank: row.try_get("rank")?,
        size: serde_json::from_value(serde_json::Value::String(row.try_get("size")?))
            .map_err(|e| StoreError::Corrupt(format!("task size: {e}")))?,
        requirements: serde_json::from_value(row.try_get("requirements_json")?)
            .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?,
        plan_only: row.try_get("plan_only")?,
        docs: serde_json::from_value(row.try_get("docs")?)
            .map_err(|e| StoreError::Corrupt(format!("task docs: {e}")))?,
    })
}

/// A dependency's `until` column (`col`): `Some` (a `NULL` reading as `merged`) when the
/// row's kind column (`kind_col`) is a task wait or a `blocked-by` link, else `None`.
pub(super) fn until_of(row: &PgRow, kind_col: &str, col: &str) -> StoreResult<Option<DependUntil>> {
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

pub(super) fn block_from(row: &PgRow) -> StoreResult<Option<BlockDetail>> {
    let Some(reason) = row.try_get::<Option<String>, _>("block_reason")? else {
        return Ok(None);
    };
    Ok(Some(BlockDetail {
        reason,
        since: row.try_get("blocked_at")?,
        waiting_on: WaitingOn::from_columns(
            row.try_get("waiting_kind")?,
            opt_id(row, "waiting_task_id")?,
            row.try_get("waiting_text")?,
        ),
        unblock: row.try_get("unblock_text")?,
        until: until_of(row, "waiting_kind", "waiting_until")?,
        ask: row.try_get("block_ask")?,
        options: serde_json::from_str(row.try_get::<&str, _>("block_options")?)
            .map_err(|e| StoreError::Corrupt(format!("block options: {e}")))?,
        question_revision: row.try_get("block_question_revision")?,
        question_since: row.try_get("block_question_at")?,
    }))
}

/// The columns `delivery_from` reads (`stages` as JSON text).
macro_rules! delivery_cols {
    () => {
        "project_id, stages::text AS stages, repo, github_enabled, release_source, tag_pattern,
         deploy_source, required_environment, updated_at"
    };
}

pub(super) fn delivery_from(row: &PgRow) -> StoreResult<ProjectDelivery> {
    Ok(ProjectDelivery {
        project_id: row.try_get::<Uuid, _>("project_id")?.into(),
        stages: stages_from_json(row.try_get("stages")?)?,
        repo: row.try_get("repo")?,
        github_enabled: row.try_get("github_enabled")?,
        release_source: parse_text(row.try_get("release_source")?)?,
        tag_pattern: row.try_get("tag_pattern")?,
        deploy_source: parse_text(row.try_get("deploy_source")?)?,
        required_environment: row.try_get("required_environment")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// Writes the project's delivery settings row (insert or replace).
pub(super) async fn upsert_delivery(c: &mut PgConnection, d: &ProjectDelivery) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO project_delivery
             (project_id, stages, repo, github_enabled, release_source, tag_pattern,
              deploy_source, required_environment, updated_at)
         VALUES ($1, $2::jsonb, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (project_id) DO UPDATE
            SET stages = excluded.stages, repo = excluded.repo,
                github_enabled = excluded.github_enabled,
                release_source = excluded.release_source,
                tag_pattern = excluded.tag_pattern,
                deploy_source = excluded.deploy_source,
                required_environment = excluded.required_environment,
                updated_at = excluded.updated_at",
    )
    .bind(d.project_id.as_uuid())
    .bind(stages_to_json(&d.stages))
    .bind(&d.repo)
    .bind(d.github_enabled)
    .bind(d.release_source.as_str())
    .bind(&d.tag_pattern)
    .bind(d.deploy_source.as_str())
    .bind(&d.required_environment)
    .bind(d.updated_at)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// A row's `delivery_stage`.
pub(super) fn opt_stage(row: &PgRow) -> StoreResult<Option<DeliveryStage>> {
    row.try_get::<Option<&str>, _>("delivery_stage")?
        .map(parse_text)
        .transpose()
}

pub(super) async fn insert_event(
    conn: &mut PgConnection,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<()> {
    let token = crate::store::token_for(event.actor, token);
    // Serialize all task events with atomic reminder progress checks. Task status writes
    // already hold this row; PR and other event-only writes need the shared lock here.
    sqlx::query("SELECT 1 FROM tasks WHERE id = $1 FOR SHARE")
        .bind(event.task_id.as_uuid())
        .fetch_optional(&mut *conn)
        .await?;
    let (agent, session) = live_actor(&mut *conn, event.actor).await?.ids();
    sqlx::query(
        "INSERT INTO task_events
             (id, task_id, kind, actor_agent_id, actor_session_id, token_id, note, payload,
              created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::jsonb, $9)",
    )
    .bind(event.id)
    .bind(event.task_id.as_uuid())
    .bind(event.kind.as_str())
    .bind(agent.map(|a| a.as_uuid()))
    .bind(session.map(|s| s.as_uuid()))
    .bind(token.map(|t| t.as_uuid()))
    .bind(&event.note)
    .bind(event.payload.as_ref().map(|p| p.to_string()))
    .bind(event.at)
    .execute(&mut *conn)
    .await?;
    close_task_delegations(&mut *conn, event.task_id, event.at).await?;
    // A status, plan or wait change records an event after it: the plan and blocked
    // episodes follow the row in this transaction.
    super::delivery_waits::follow_task_event(&mut *conn, event).await?;
    // The task's timeline spans follow the same row (`store::task_spans`).
    super::task_spans::follow_task_event(&mut *conn, event).await?;
    // Every change to a task's flow marks (created, claimed, done, reopened, a stage)
    // records an event after it: the task-flow rollup follows in this transaction.
    super::task_flow::refresh_task_flow(conn, event.task_id).await
}

/// The task's outcome closes its delegations: when `task` is `done` or `cancelled`, every
/// `active` delegation linked to it becomes `done` (finished at `at`). Every status change
/// records an event, so `insert_event` runs this inside the change's transaction.
async fn close_task_delegations(
    conn: &mut PgConnection,
    task: TaskId,
    at: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE delegations
            SET status = 'done', finished_at = COALESCE(finished_at, $1), finished_by = 'task'
          WHERE task_id = $2 AND status = 'active'
            AND EXISTS (SELECT 1 FROM tasks
                         WHERE id = $2 AND status IN ('done', 'cancelled'))",
    )
    .bind(at)
    .bind(task.as_uuid())
    .execute(&mut *conn)
    .await?;
    Ok(())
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
/// `$until` (a column or a bound parameter; `NULL` reads as `merged`): it is `done` or
/// `cancelled`, or its own delivery stage (its `task_stages`) ranks at or above `until`
/// (`DependUntil::satisfied`; `done` ranks above every stage). The one rule behind the claim
/// gate (`blockers_clear!`), `UNSATISFIED_SQL`, `unsatisfied_blockers_of`, `wait_allowed`
/// and `unblock_waiting`'s selection; a wait additionally ignores a cancelled target.
macro_rules! link_satisfied {
    ($until:literal) => {
        concat!(
            "(bt.status IN ('done', 'cancelled')
              OR EXISTS (SELECT 1 FROM task_stages bs
                          WHERE bs.task_id = bt.id
                            AND ",
            $crate::delivery::stages::stage_rank_sql!("bs.stage"),
            " >= ",
            $crate::delivery::stages::until_rank_sql!($until),
            "))"
        )
    };
}

/// The claim gate: no unsatisfied `blocked-by` blocker of the `tasks` row (or the row aliased
/// `$t`): every blocker satisfies its link's `until_stage` (`link_satisfied!`). Every reader
/// of the rule uses this fragment (or `UNSATISFIED_SQL`, its list form).
macro_rules! blockers_clear {
    () => {
        blockers_clear!("tasks")
    };
    ($t:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM task_links bl
                           JOIN tasks bt ON bt.id = bl.target_id
                          WHERE bl.task_id = ",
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
        concat!("(", $t, ".plan_only OR ", blockers_clear!($t), ")")
    };
}

/// The queue's "has work of its own" rule for task `$t`: a leaf, or a parent with a child
/// still actionable, i.e. not `delivering` or `done` and not at `merged` or later. A parent
/// whose every child is delivered or done, with no open PR of its own (its own CI or
/// conflict fix is work), is not routed, ticked or reserved for.
macro_rules! queue_has_work {
    () => {
        queue_has_work!("tasks")
    };
    ($t:literal) => {
        concat!(
            "(EXISTS (SELECT 1 FROM task_prs pr WHERE pr.task_id = ",
            $t,
            ".id AND pr.state = 'open') OR NOT EXISTS (SELECT 1 FROM tasks ch WHERE ch.parent_id = ",
            $t,
            ".id) OR EXISTS (SELECT 1 FROM tasks ch WHERE ch.parent_id = ",
            $t,
            ".id AND ch.status NOT IN ('delivering', 'done')
                AND NOT EXISTS (SELECT 1 FROM task_stages st
                                 WHERE st.task_id = ch.id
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

/// Whether task `$id`'s top-level ancestor is acked: a subtask that reaches `done` under it
/// is acked with it, since the board only offers top-level tasks to ack.
macro_rules! top_acked {
    ($id:literal) => {
        concat!(
            "EXISTS (WITH RECURSIVE up(id, parent_id, acked_at) AS (
                         SELECT p.id, p.parent_id, p.acked_at FROM tasks c
                           JOIN tasks p ON p.id = c.parent_id
                          WHERE c.id = ",
            $id,
            "
                         UNION
                         SELECT t.id, t.parent_id, t.acked_at FROM tasks t
                           JOIN up ON t.id = up.parent_id)
                     SELECT 1 FROM up WHERE up.parent_id IS NULL AND up.acked_at IS NOT NULL)"
        )
    };
}

/// The lock order for `tasks` rows on Postgres, as a transaction-scoped advisory lock.
///
/// **Rule:** a transaction that may lock more than one `tasks` row takes `TASK_LOCK` first,
/// before any row lock. Those transactions are:
/// - transitions and claims of a subtask (`record_event` locks the parent after the child);
/// - delivery writes: PR links and unlinks, stage moves, mark-done and stage saves;
/// - transitions to `done` (they lock the tasks waiting on them, see `unblock_waiting`);
/// - writes of a wait on a task (they must see every committed wait and `done`);
/// - `claim_next_task`, heartbeat lease renewal and done-acks (multi-row statements).
///
/// Every other write locks at most one `tasks` row and, once it holds it, waits for no other
/// `tasks` row, so it can never close a cycle; and the writers that lock several rows run one
/// at a time, each acquiring the advisory lock while holding no row. So no two task writes
/// deadlock, whatever rows they touch. SQLite needs none of this: a write transaction takes
/// the database's single write lock up front (`BEGIN IMMEDIATE`).
///
/// The lock also keeps the wait rule sound: under READ COMMITTED, without it a task could
/// start waiting on another that finished concurrently and never be unblocked.
///
/// Keyed per scope (`scope_lock`), so unrelated scopes do not serialise.
pub(super) const TASK_LOCK: i32 = 0x6178_6c77; // "axlw"

/// Serialises adoption (a project merge) with every other write: writes hold it shared
/// for their whole transaction, taken first (before `TASK_LOCK` and any row lock); an
/// adoption holds it exclusively. See `merge_project`'s rule. Keyed per scope
/// (`scope_lock`).
pub(super) const MERGE_LOCK: i32 = 0x6178_6c6d; // "axlm"

/// Serialises writes of applied config snapshots (`apply_config_snapshot`). Keyed per scope
/// (`scope_lock`).
pub(super) const CONFIG_LOCK: i32 = 0x6178_6c63; // "axlc"

/// Takes the advisory lock `class` for this transaction's scope, exclusively: the two-key
/// form `(class, hashtext(scope))`, so the same class in two scopes are two locks. The scope
/// is the one `ScopedPool` bound, read back with `current_setting`, so a lock can never name
/// another scope; outside a bound transaction `current_setting` raises.
///
/// The classes (`TASK_LOCK`, `MERGE_LOCK`, the settings lock) must differ from the other
/// two-key classes: the import lock's and the delegation lock's.
pub(super) async fn scope_lock(c: &mut PgConnection, class: i32) -> StoreResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id')))")
        .bind(class)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// `scope_lock`, shared.
pub(super) async fn scope_lock_shared(c: &mut PgConnection, class: i32) -> StoreResult<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared($1, hashtext(current_setting('axl.scope_id')))",
    )
    .bind(class)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// A write transaction: bound to the scope, then `MERGE_LOCK` shared, before anything else.
pub(super) async fn begin(
    db: &ScopedPool,
) -> StoreResult<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = db.write().await?;
    scope_lock_shared(&mut tx, MERGE_LOCK).await?;
    Ok(tx)
}

/// The project `id` now is: itself, or the project a merge folded it into.
pub(super) async fn live_project(c: &mut PgConnection, id: ProjectId) -> StoreResult<ProjectId> {
    let live: Uuid =
        sqlx::query_scalar("SELECT COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)")
            .bind(id.as_uuid())
            .fetch_one(&mut *c)
            .await?;
    Ok(live.into())
}

/// The agent `id` now is: itself, or the agent a merge folded it into.
pub(super) async fn live_agent(c: &mut PgConnection, id: AgentId) -> StoreResult<AgentId> {
    let live: Uuid =
        sqlx::query_scalar("SELECT COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)")
            .bind(id.as_uuid())
            .fetch_one(&mut *c)
            .await?;
    Ok(live.into())
}

pub(super) async fn live_actor(c: &mut PgConnection, actor: Actor) -> StoreResult<Actor> {
    Ok(match actor {
        Actor::Agent(a, s) => Actor::Agent(live_agent(c, a).await?, s),
        Actor::Human => Actor::Human,
    })
}

/// `task` with every project and agent id it stores resolved (see `merge_project`'s rule):
/// its project, its creator, and the projects of its request chain.
pub(super) async fn live_task(c: &mut PgConnection, task: &Task) -> StoreResult<Task> {
    let mut live = task.clone();
    live.project_id = live_project(c, task.project_id).await?;
    live.created_by = live_actor(c, task.created_by).await?;
    for p in &mut live.request_chain {
        *p = live_project(c, *p).await?;
    }
    Ok(live)
}

/// `m` with every project and agent id it stores resolved (see `merge_project`'s rule).
pub(super) async fn live_message(c: &mut PgConnection, m: &Message) -> StoreResult<Message> {
    let mut m = m.clone();
    if let Some(p) = m.project_id {
        m.project_id = Some(live_project(c, p).await?);
    }
    m.to = match m.to {
        Address::Project(p) => Address::Project(live_project(c, p).await?),
        Address::Agent(a) => Address::Agent(live_agent(c, a).await?),
        other => other,
    };
    m.from = live_actor(c, m.from).await?;
    Ok(m)
}

pub(super) async fn task_lock(conn: &mut PgConnection) -> StoreResult<()> {
    scope_lock(conn, TASK_LOCK).await
}

/// Whether `task` is a subtask (its writes lock its parent too). `parent_id` only ever changes
/// from NULL to a parent, in `move_task` under `TASK_LOCK`; a write that read "top-level"
/// just before a move commits and then follows the new parent can lock the parent without
/// `TASK_LOCK`. That narrow window can at worst make Postgres abort one of two deadlocked
/// writes (an error the caller may retry), never corrupt state.
pub(super) async fn is_subtask(conn: &mut PgConnection, task: TaskId) -> StoreResult<bool> {
    Ok(
        sqlx::query_scalar::<_, Option<Uuid>>("SELECT parent_id FROM tasks WHERE id = $1")
            .bind(task.as_uuid())
            .fetch_optional(&mut *conn)
            .await?
            .flatten()
            .is_some(),
    )
}

/// Whether `task` may wait on `target` until it reaches `until` (see `BlockWrite`): the
/// target exists, is not closed, and does not already satisfy `until` (`link_satisfied!`:
/// the wait would never be cleared), is
/// neither the task nor one of its ancestors, and the chain of tasks the target depends on
/// (the tasks blocked tasks wait on and `blocked-by` blockers, transitively) never reaches
/// `task`: either kind of edge closing a cycle would deadlock both.
pub(super) async fn wait_allowed(
    conn: &mut PgConnection,
    task: TaskId,
    target: TaskId,
    until: DependUntil,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT EXISTS (SELECT 1 FROM tasks bt WHERE bt.id = $1 AND NOT ",
        link_satisfied!("$3::text"),
        ")
            AND $1 <> $2
            AND $1 NOT IN (WITH RECURSIVE anc(id) AS (
                               SELECT parent_id FROM tasks WHERE id = $2 AND parent_id IS NOT NULL
                               UNION
                               SELECT t.parent_id FROM tasks t JOIN anc ON t.id = anc.id
                                WHERE t.parent_id IS NOT NULL)
                           SELECT id FROM anc)
            AND $2 NOT IN (WITH RECURSIVE edges(src, dst) AS (
                               SELECT id, waiting_task_id FROM tasks
                                WHERE status = 'blocked' AND waiting_kind = 'task'
                                  AND waiting_task_id IS NOT NULL
                               UNION ALL
                               SELECT task_id, target_id FROM task_links
                                WHERE kind = 'blocked-by'),
                           chain(id) AS (
                               SELECT $1::uuid
                               UNION
                               SELECT edges.dst FROM chain JOIN edges ON edges.src = chain.id)
                           SELECT id FROM chain)"
    ))
    .bind(target.as_uuid())
    .bind(task.as_uuid())
    .bind(until.as_str())
    .fetch_one(&mut *conn)
    .await?)
}

/// `done` just became done or cancelled, or reached a stage (see `reached`): applies `rule` to every
/// blocked task waiting on it whose `waiting_until` it now satisfies (`link_satisfied!`).
/// The caller holds `TASK_LOCK`, taken before its first row lock.
#[allow(clippy::too_many_arguments)]
pub(super) async fn unblock_waiting(
    conn: &mut PgConnection,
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
         WHERE status = 'blocked' AND waiting_kind = 'task' AND waiting_task_id = $1
           AND EXISTS (SELECT 1 FROM tasks bt
                        WHERE bt.id = $1 AND ",
        link_satisfied!("tasks.waiting_until"),
        ")
         ORDER BY created_at, id FOR UPDATE OF tasks"
    ))
    .bind(done.id.as_uuid())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let mut out = Vec::with_capacity(waiting.len());
    for dep in waiting {
        // The holder: the owner's session if it is live, else the newest live session of the
        // same agent, one with a wake channel first (as `adopt_task` picks); none reopens it.
        let holder: Option<uuid::Uuid> = match (dep.owner_agent_id, dep.owner_session_id) {
            (Some(agent), Some(s)) => {
                // The owner's session row is locked through the move, as in `adopt_orphaned`:
                // a heartbeat of it waits for this commit, and one committed before is seen.
                sqlx::query("SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE")
                    .bind(s.as_uuid())
                    .execute(&mut *conn)
                    .await?;
                sqlx::query_scalar(
                    "SELECT id FROM sessions
                      WHERE agent_id = $1 AND last_heartbeat_at >= $2
                      ORDER BY id = $3 DESC, wake_channel = 'none', last_heartbeat_at DESC, id
                      LIMIT 1",
                )
                .bind(agent.as_uuid())
                .bind(rule.live_since)
                .bind(s.as_uuid())
                .fetch_optional(&mut *conn)
                .await?
            }
            _ => None,
        };
        let live = holder.is_some();
        let row = if let Some(holder) = holder {
            sqlx::query(concat!(
                "UPDATE tasks SET status = 'claimed', owner_session_id = $4, lease_expires_at = $1, ",
                clear_block!(),
                ", version = version + 1, updated_at = $2
                 WHERE id = $3 AND status = 'blocked' RETURNING ",
                task_cols!()
            ))
            .bind(now + dep.lease_ttl.unwrap_or(rule.default_ttl))
            .bind(now)
            .bind(dep.id.as_uuid())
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
                ", version = version + 1, updated_at = $1
                 WHERE id = $2 AND status = 'blocked' RETURNING ",
                task_cols!()
            ))
            .bind(now)
            .bind(dep.id.as_uuid())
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
                "UPDATE pending_wakes p SET session_id = $2
                  WHERE p.session_id = $1 AND p.task_id = $3
                    AND NOT EXISTS (SELECT 1 FROM pending_wakes o
                                     WHERE o.session_id = $2 AND o.task_id = $3)",
            )
            .bind(from.as_uuid())
            .bind(to.as_uuid())
            .bind(task.id.as_uuid())
            .execute(&mut *conn)
            .await?;
            sqlx::query("DELETE FROM pending_wakes WHERE session_id = $1 AND task_id = $2")
                .bind(from.as_uuid())
                .bind(task.id.as_uuid())
                .execute(&mut *conn)
                .await?;
        }
        // `task` came back with its block cleared: the wait's `until` is on `dep`.
        let (event, note) = unblocked_records(&dep, done, reached, detail, !live, actor, now);
        record_event(&mut *conn, &task, &event, token).await?;
        let noticed = issue_notice(
            &mut *conn,
            task.id,
            done.id,
            reached,
            NoticeKind::Unblock,
            detail,
            now,
        )
        .await?;
        if noticed {
            insert_message(&mut *conn, &note, token).await?;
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
/// task.
const UNSATISFIED_SQL: &str = concat!(
    "SELECT bt.id, bt.title FROM task_links bl
       JOIN tasks bt ON bt.id = bl.target_id
      WHERE bl.task_id = $1 AND bl.kind = 'blocked-by' AND NOT ",
    link_satisfied!("bl.until_stage"),
    " ORDER BY bt.created_at, bt.id"
);

/// The unsatisfied blockers of `task` on `conn`.
pub(super) async fn unsatisfied_in(
    conn: &mut PgConnection,
    task: TaskId,
) -> StoreResult<Vec<Blocker>> {
    sqlx::query(UNSATISFIED_SQL)
        .bind(task.as_uuid())
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .map(|row| {
            Ok(Blocker {
                id: row.try_get::<Uuid, _>("id")?.into(),
                title: row.try_get("title")?,
            })
        })
        .collect()
}

/// `blocker` is satisfied (`reached`): every open task it blocks that has no unsatisfied
/// blocker left gets an `unblocked` event and a note in its thread, once per gating. The
/// event records the `blocked-by` links the release covers (`gating`: each link's blocker and
/// `created_at`, read under `TASK_LOCK`); a task with a release that covers every link it has
/// now is skipped. So a blocker merged and then done, or a second blocker finishing after the
/// release, releases nothing more, while a link added after the release is not covered and
/// its blocker's satisfaction releases the task again. Link writes and every write that can
/// satisfy a blocker hold `TASK_LOCK`, so "after" is commit order, not request time; and two
/// blockers satisfied at once are serialised, so exactly one sees the task free.
#[allow(clippy::too_many_arguments)]
async fn release_dependents(
    conn: &mut PgConnection,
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
         WHERE status = 'open'
           AND EXISTS (SELECT 1 FROM task_links l
                        WHERE l.task_id = tasks.id AND l.target_id = $1
                          AND l.kind = 'blocked-by')
           AND NOT EXISTS (SELECT 1 FROM task_events e
                            WHERE e.task_id = tasks.id AND e.kind = 'unblocked'
                              AND jsonb_typeof(e.payload -> 'gating') = 'array'
                              AND NOT EXISTS (
                                  SELECT 1 FROM task_links g
                                   WHERE g.task_id = tasks.id AND g.kind = 'blocked-by'
                                     AND NOT (e.payload -> 'gating') @> jsonb_build_array(
                                         jsonb_build_object('id', g.target_id,
                                                            'at', g.created_at))))
           AND ",
        blockers_clear!(),
        " ORDER BY created_at, id"
    ))
    .bind(blocker.id.as_uuid())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let mut out = Vec::with_capacity(free.len());
    for task in free {
        let (mut event, note) = released_records(&task, blocker, reached, detail, actor, now);
        // The links this release covers, as they stand under `TASK_LOCK`.
        let gating: serde_json::Value = sqlx::query_scalar(
            "SELECT COALESCE(jsonb_agg(jsonb_build_object('id', target_id, 'at', created_at)),
                             '[]'::jsonb)
               FROM task_links WHERE task_id = $1 AND kind = 'blocked-by'",
        )
        .bind(task.id.as_uuid())
        .fetch_one(&mut *conn)
        .await?;
        if let Some(p) = event.payload.as_mut() {
            p["gating"] = gating;
        }
        insert_event(&mut *conn, &event, token).await?;
        let noticed = issue_notice(
            &mut *conn,
            task.id,
            blocker.id,
            reached,
            NoticeKind::Unblock,
            detail,
            now,
        )
        .await?;
        if noticed {
            insert_message(&mut *conn, &note, token).await?;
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
/// the dependencies waiting for that stage. Others are skipped. The caller holds
/// `TASK_LOCK`.
pub(super) async fn unblock_done(
    conn: &mut PgConnection,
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
        let own = own_stage(&mut *conn, t.id).await?;
        let Some(reached) = Reached::of(t, own) else {
            continue;
        };
        let detail = reached_detail(&mut *conn, t, own).await?;
        if let Some(rule) = rule {
            out.extend(
                unblock_waiting(&mut *conn, t, reached, &detail, now, actor, token, rule).await?,
            );
        }
        out.extend(release_dependents(&mut *conn, t, reached, &detail, now, actor, token).await?);
        out.extend(tell_related(&mut *conn, t, reached, &detail, now, token).await?);
    }
    Ok(out)
}

/// Records the notice `(dependent, blocker, reached, kind)` in the ledger, in the caller's
/// transaction (scope: the bound scope, under row-level security). `true` when this call
/// inserted it: the caller then writes the note. A notice issued before (a replayed stage
/// move, or a racing one: its insert waits for the first to commit, then does nothing) is
/// left as it is, and `false` tells the caller not to write the note again.
pub(super) async fn issue_notice(
    conn: &mut PgConnection,
    dependent: TaskId,
    blocker: TaskId,
    reached: Reached,
    kind: NoticeKind,
    detail: &ReachedDetail,
    now: OffsetDateTime,
) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO dependency_notices
                (dependent_id, blocker_id, stage, kind, version, url, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (scope_id, dependent_id, blocker_id, stage, kind) DO NOTHING",
    )
    .bind(dependent.as_uuid())
    .bind(blocker.as_uuid())
    .bind(reached.as_str())
    .bind(kind.as_str())
    .bind(detail.version.as_deref())
    .bind(detail.url.as_deref())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// `blocker` reached `reached`: every task linked to it by `relates` or `follow-up` (either
/// direction) that is not done or cancelled gets one FYI note in its thread, once per stage
/// (the ledger's `fyi` rows). The tasks are not changed and nobody is woken.
async fn tell_related(
    conn: &mut PgConnection,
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
         WHERE id <> $1 AND status NOT IN ('done', 'cancelled')
           AND id IN (SELECT target_id FROM task_links
                       WHERE task_id = $1 AND kind IN ('relates', 'follow-up')
                      UNION
                      SELECT task_id FROM task_links
                       WHERE target_id = $1 AND kind IN ('relates', 'follow-up'))
         ORDER BY created_at, id"
    ))
    .bind(blocker.id.as_uuid())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let mut out = Vec::new();
    for task in related {
        if !issue_notice(
            &mut *conn,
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
        insert_message(&mut *conn, &note, token).await?;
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
    conn: &mut PgConnection,
    task: &Task,
    own: Option<DeliveryStage>,
) -> StoreResult<ReachedDetail> {
    let detail: Option<String> = match own {
        Some(stage) => sqlx::query_scalar(
            "SELECT detail::text FROM task_stages WHERE task_id = $1 AND stage = $2",
        )
        .bind(task.id.as_uuid())
        .bind(stage.as_str())
        .fetch_optional(&mut *conn)
        .await?
        .flatten(),
        None => None,
    };
    let detail = detail.and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok());
    let project: String = sqlx::query_scalar("SELECT key FROM projects WHERE id = $1")
        .bind(task.project_id.as_uuid())
        .fetch_optional(&mut *conn)
        .await?
        .unwrap_or_default();
    Ok(ReachedDetail::new(own, detail.as_ref(), project))
}

/// Appends `event` to the task's history, then runs the parent rule up the tree (see
/// `parent_step`). Runs inside the transaction of the task's change. Returns the tasks on
/// which this change recorded `children_complete` (it closed that task's last open child),
/// lowest first (see `Transitioned::children_complete`).
pub(super) async fn record_event(
    conn: &mut PgConnection,
    task: &Task,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<Vec<TaskId>> {
    record_event_into(conn, task, event, token, &mut Vec::new()).await
}

/// `record_event`, adding to `moved` every ancestor the parent rule changed. A parent the
/// rule moved records its own event, which runs the rule for the grandparent in turn. Locks
/// are always taken child first, then parent, so concurrent changes up one tree queue rather
/// than deadlock.
pub(super) async fn record_event_into(
    conn: &mut PgConnection,
    task: &Task,
    event: &TaskEvent,
    token: Option<TokenId>,
    moved: &mut Vec<Task>,
) -> StoreResult<Vec<TaskId>> {
    insert_event(conn, event, token).await?;
    let mut closed = Vec::new();
    let (mut child, mut source) = (task.clone(), event.clone());
    while let Some(parent) = child.parent_id {
        match parent_step(conn, &child, parent, &source, token).await? {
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
                insert_event(conn, &ev, token).await?;
                push_moved(moved, p.clone());
                (child, source) = (p, ev);
            }
            ParentStep::Moved(p, ev) => {
                insert_event(conn, &ev, token).await?;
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
/// parent Axle created (`auto_parent`, see `auto_finish`).
///
/// The parent row is locked first, before anything references it (the event insert takes a
/// shared key lock on it, and two children each holding one while waiting for the exclusive
/// lock would deadlock), and the children, stages and PR are read in statements of their own
/// after the lock: a concurrent change of a sibling either committed before (and is seen) or
/// queues on this lock and runs the rule again after this commit.
pub(super) async fn parent_step(
    conn: &mut PgConnection,
    child: &Task,
    parent: TaskId,
    source: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<ParentStep> {
    let Some(row) = sqlx::query(
        "SELECT status, delivery_stage, project_id, auto_parent, expected_prs FROM tasks WHERE id = $1
            FOR UPDATE",
    )
    .bind(parent.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(ParentStep::Unchanged);
    };
    if let Some(bubbled) = child_event(child, parent, source) {
        insert_event(conn, &bubbled, token).await?;
    }
    let status: TaskStatus = parse_text(row.try_get("status")?)?;
    if status == TaskStatus::Delivering {
        let project: ProjectId = row.try_get::<Uuid, _>("project_id")?.into();
        let moved = follow_children(conn, parent, project, opt_stage(&row)?, source).await?;
        return Ok(match moved {
            Some((p, ev)) => ParentStep::Moved(p, ev),
            None => ParentStep::Unchanged,
        });
    }
    if !closes_child(source) {
        return Ok(ParentStep::Unchanged);
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks WHERE parent_id = $1 AND status NOT IN ('done', 'cancelled')",
    )
    .bind(parent.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    if open > 0 {
        return Ok(ParentStep::Unchanged);
    }
    // After the row lock above, so a concurrent block edit is either seen or waits.
    let status =
        if status == TaskStatus::Blocked && lift_autonomy_block(conn, parent, source).await? {
            TaskStatus::Claimed
        } else {
            status
        };
    close_parent(conn, parent, &row, status, source, token).await
}

/// The tail of the parent rule, once none of `parent`'s children is open: records
/// `children_complete` and moves a `claimed` parent to `review`, or finishes a `claimed`
/// parent Axle created (`auto_parent`, see `auto_finish`). `row` is the parent's row as
/// `parent_step` reads (and locks) it; `status` its status after any lifted autonomy block.
async fn close_parent(
    conn: &mut PgConnection,
    parent: TaskId,
    row: &PgRow,
    status: TaskStatus,
    source: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<ParentStep> {
    if status == TaskStatus::Claimed && row.try_get::<bool, _>("auto_parent")? {
        let project: ProjectId = row.try_get::<Uuid, _>("project_id")?.into();
        let finish = auto_finish(
            &project_stages(conn, project).await?,
            own_stage(conn, parent).await?,
            pr_of(conn, parent).await?.is_some(),
            &child_states(conn, parent).await?,
        );
        if !matches!(finish, AutoFinish::Cancelled)
            && let Some(total) = row.try_get::<Option<i64>, _>("expected_prs")?
            && !super::delivery::stack_ready(conn, parent, total).await?
        {
            insert_event(conn, &children_complete_event(parent, source), token).await?;
            return Ok(ParentStep::ChildrenComplete(None));
        }
        if let Some(p) = auto_finish_row(conn, parent, finish, source).await? {
            insert_event(conn, &children_complete_event(parent, source), token).await?;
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
                    version = version + 1, updated_at = $2
              WHERE id = $1
              RETURNING ",
            task_cols!()
        ))
        .bind(parent.as_uuid())
        .bind(source.at)
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?,
        TaskStatus::Open | TaskStatus::Planning | TaskStatus::Blocked | TaskStatus::Review => None,
        _ => return Ok(ParentStep::Unchanged),
    };
    insert_event(conn, &children_complete_event(parent, source), token).await?;
    Ok(ParentStep::ChildrenComplete(updated))
}

/// The parent rule for a `blocked` parent whose children all closed before the rule lifted
/// autonomy's block (the periodic sweep, see `Store::sweep_closed_parents`), at `source`
/// (`parent_sweep_source`): while it is still `blocked` with no open child and its block is
/// autonomy's, lifts the block and moves the parent on as its last child closing would have,
/// up the tree. `None` when it stays. The caller holds `TASK_LOCK`; the parent row is locked
/// first and its children read after the lock, as in `parent_step`.
pub(super) async fn sweep_parent(
    conn: &mut PgConnection,
    parent: TaskId,
    source: &TaskEvent,
    unblock: Option<UnblockRule>,
) -> StoreResult<Option<Transitioned>> {
    let Some(row) = sqlx::query(
        "SELECT status, delivery_stage, project_id, auto_parent, expected_prs FROM tasks
          WHERE id = $1 AND status = 'blocked'
            FOR UPDATE",
    )
    .bind(parent.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks WHERE parent_id = $1 AND status NOT IN ('done', 'cancelled')",
    )
    .bind(parent.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    if open > 0 || !lift_autonomy_block(conn, parent, source).await? {
        return Ok(None);
    }
    let (mut moved, mut closed) = (Vec::new(), vec![parent]);
    let task = match close_parent(conn, parent, &row, TaskStatus::Claimed, source, None).await? {
        ParentStep::ChildrenComplete(Some(p)) => {
            push_moved(&mut moved, p.clone());
            p
        }
        ParentStep::Finished(p, ev) => {
            push_moved(&mut moved, p.clone());
            closed.extend(record_event_into(conn, &p, &ev, None, &mut moved).await?);
            p
        }
        // Unreachable: the lift left it `claimed` in this transaction.
        _ => return Ok(None),
    };
    let unblocked = unblock_done(conn, &moved, source.at, source.actor, None, unblock).await?;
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
    conn: &mut PgConnection,
    parent: TaskId,
    source: &TaskEvent,
) -> StoreResult<bool> {
    let autonomy: Option<bool> = sqlx::query_scalar(
        "SELECT kind = 'blocked' AND COALESCE(payload->>'by' = 'autonomy', false)
           FROM task_events
          WHERE task_id = $1 AND kind IN ('blocked', 'block_updated')
          ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(parent.as_uuid())
    .fetch_optional(&mut *conn)
    .await?;
    if autonomy != Some(true) {
        return Ok(false);
    }
    let lifted = sqlx::query(concat!(
        "UPDATE tasks SET status = 'claimed', ",
        clear_block!(),
        ", version = version + 1, updated_at = $2
          WHERE id = $1 AND status = 'blocked'"
    ))
    .bind(parent.as_uuid())
    .bind(source.at)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(lifted == 1)
}

/// Moves the `claimed` parent Axle created (its row locked by the caller) to where `finish`
/// sends it, at the time of the change `source`: the row as updated (`None` when it is no
/// longer `claimed`). Its lease ends; a `done` one gets `done_at`, a `delivering` one its
/// stage.
async fn auto_finish_row(
    conn: &mut PgConnection,
    parent: TaskId,
    finish: AutoFinish,
    source: &TaskEvent,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "UPDATE tasks
            SET status = $3, lease_expires_at = NULL,
                done_at = CASE WHEN $3 = 'done' THEN $1 ELSE NULL END,
                acked_at = CASE WHEN $3 = 'done' AND ",
        top_acked!("$2"),
        " THEN $1 ELSE acked_at END,
                delivery_stage = COALESCE($4, delivery_stage),
                version = version + 1, updated_at = $1
          WHERE id = $2 AND status = 'claimed'
          RETURNING ",
        task_cols!()
    ))
    .bind(source.at)
    .bind(parent.as_uuid())
    .bind(finish.status().as_str())
    .bind(finish.stage().map(|s| s.as_str()))
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

/// The parent rule's forward-only stage move. Binds: at, id, stage, stage rank.
pub(super) static PARENT_STAGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks SET delivery_stage = $3, version = version + 1, updated_at = $1
          WHERE id = $2 AND status = 'delivering' AND {STAGE_RANK_SQL} < $4::int4
          RETURNING {}",
        task_cols!()
    )
});

/// `recompute_parent` applied to the `delivering` task `parent` (shown at `stage`, its row
/// locked by the caller), for the change `source`: the row as moved and the event recording
/// the move (not yet appended), or `None` when it stays. The PR, own stage (its
/// `task_stages`, see `ParentState`), stages and children are read in statements of their
/// own after the lock.
pub(super) async fn follow_children(
    conn: &mut PgConnection,
    parent: TaskId,
    project: ProjectId,
    stage: Option<DeliveryStage>,
    source: &TaskEvent,
) -> StoreResult<Option<(Task, TaskEvent)>> {
    let has_pr = pr_of(conn, parent).await?.is_some();
    let state = ParentState {
        stage,
        has_pr,
        own: own_stage(conn, parent).await?,
    };
    let stages = project_stages(conn, project).await?;
    let children = child_states(conn, parent).await?;
    let Some(change) = recompute_parent(&stages, &state, &children) else {
        return Ok(None);
    };
    let query = match change {
        // A done parent keeps the furthest stage it showed or its own PR reached, so a
        // release that closes it is not hidden behind the derived `merged`.
        ParentMove::Done => sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = $1,
                    acked_at = CASE WHEN ",
            top_acked!("$2"),
            " THEN $1 ELSE acked_at END,
                    delivery_stage = COALESCE($3, delivery_stage),
                    version = version + 1, updated_at = $1
              WHERE id = $2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(source.at)
        .bind(parent.as_uuid())
        .bind(state.stage.max(state.own).map(|s| s.as_str())),
        ParentMove::Stage(stage) => sqlx::query(PARENT_STAGE_SQL.as_str())
            .bind(source.at)
            .bind(parent.as_uuid())
            .bind(stage.as_str())
            .bind(i32::from(stage.rank())),
    };
    let updated = query
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
    Ok(updated.map(|p| (p, parent_move_event(parent, change, source))))
}

/// The furthest stage the task's own PR reached (its `task_stages` rows).
pub(super) async fn own_stage(
    conn: &mut PgConnection,
    task: TaskId,
) -> StoreResult<Option<DeliveryStage>> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT stage FROM task_stages WHERE task_id = $1")
        .bind(task.as_uuid())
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
    conn: &mut PgConnection,
    project: ProjectId,
) -> StoreResult<Vec<DeliveryStage>> {
    let stages: Option<String> =
        sqlx::query_scalar("SELECT stages::text FROM project_delivery WHERE project_id = $1")
            .bind(project.as_uuid())
            .fetch_optional(&mut *conn)
            .await?;
    stages.map_or(Ok(Vec::new()), |s| stages_from_json(&s))
}

/// What the parent rule needs of each child of `parent`.
pub(super) async fn child_states(
    conn: &mut PgConnection,
    parent: TaskId,
) -> StoreResult<Vec<ChildState>> {
    sqlx::query("SELECT status, delivery_stage FROM tasks WHERE parent_id = $1")
        .bind(parent.as_uuid())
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

/// The `task_prs` columns `pr_from` reads (`ci_failing` as JSON text).
macro_rules! pr_cols {
    () => {
        "task_id, project_id, repo, number, url, linked_by, head_ref, base_ref, head_sha, title,
         state, merged_at, merge_commit_sha, ci_state, ci_failing::text AS ci_failing,
         checked_at, mergeable, review_state, review_comment_cursor, review_cursor, review_rounds,
         linked_at, stacked_on_task, stacked_on_number, restack_sha, default_branch,
         ci_failing_since, closed_at, codex_commits, review_requested_head, review_wanted_head,
         review_cap_reached, review_cap_noted, review_diff_head, review_diff_hash,
         merge_queue_state, merge_queue_position, merge_queue_head, codex_clean_commits,
         review_next_counted"
    };
}

pub(super) fn pr_from(row: &PgRow) -> StoreResult<TaskPr> {
    Ok(TaskPr {
        task_id: row.try_get::<Uuid, _>("task_id")?.into(),
        project_id: row.try_get::<Uuid, _>("project_id")?.into(),
        repo: row.try_get("repo")?,
        number: row.try_get("number")?,
        url: row.try_get("url")?,
        linked_by: parse_text(row.try_get("linked_by")?)?,
        head_ref: row.try_get("head_ref")?,
        base_ref: row.try_get("base_ref")?,
        head_sha: row.try_get("head_sha")?,
        title: row.try_get("title")?,
        state: parse_text(row.try_get("state")?)?,
        merged_at: row.try_get("merged_at")?,
        merge_commit_sha: row.try_get("merge_commit_sha")?,
        ci_state: parse_text(row.try_get("ci_state")?)?,
        ci_failing: serde_json::from_str(row.try_get("ci_failing")?)
            .map_err(|e| StoreError::Corrupt(format!("ci_failing: {e}")))?,
        checked_at: row.try_get("checked_at")?,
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
        linked_at: row.try_get("linked_at")?,
        position: 1,
        of: 1,
        stacked_on: match (
            row.try_get::<Option<Uuid>, _>("stacked_on_task")?,
            row.try_get::<Option<i64>, _>("stacked_on_number")?,
        ) {
            (Some(t), Some(n)) => Some((t.into(), n)),
            _ => None,
        },
        restack_sha: row.try_get("restack_sha")?,
        default_branch: row.try_get("default_branch")?,
        ci_failing_since: row.try_get("ci_failing_since")?,
        closed_at: row.try_get("closed_at")?,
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
pub(super) async fn prs_of(conn: &mut PgConnection, task: TaskId) -> StoreResult<Vec<TaskPr>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        pr_cols!(),
        " FROM task_prs WHERE task_id = $1"
    ))
    .bind(task.as_uuid())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(pr_from)
    .collect::<StoreResult<Vec<_>>>()?;
    Ok(crate::store::stack_order(&rows))
}

/// The task's PR as one: the last open of its stack, else the last merged (`current_pr`).
pub(super) async fn pr_of(conn: &mut PgConnection, task: TaskId) -> StoreResult<Option<TaskPr>> {
    Ok(crate::store::current_pr(&prs_of(conn, task).await?).cloned())
}

/// Locks and reads the task row.
pub(super) async fn task_locked(conn: &mut PgConnection, id: TaskId) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks WHERE id = $1 FOR UPDATE"
    ))
    .bind(id.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

/// Project / task messages (alias `m`) due to `$1` (agent, or NULL for the human) that it has
/// no row for yet: broadcasts to its home project after its cursor, and posts in threads of
/// tasks it owns or created. Never its own mail. For the human this is always empty:
/// `insert_message` writes its row for an agent's post in a thread of a task it created at
/// send time, so its reads never use this rule. A row of an agent folded into `$1` counts as
/// its row: a fold moves task ownership and creation to the survivor, and a post the folded
/// agent already acked must not come back unread. A delivery that was separately due to the
/// survivor is not hidden: the merge gives it its own row before the fold.
///
/// Expands to `<derived table> m WHERE …`: use it after `FROM`, and extend it with `AND`.
/// The candidates are driven from the agent's few cursors and tasks (a scan of `messages`
/// with the two rules OR-ed took 110+ ms in production to find nothing). Threads of live
/// tasks are read in full (`tasks_live_owner_agent`, `tasks_live_creator_agent`); threads of
/// closed tasks only after the agent's task-mail watermark, bound as `$wm` (read it with
/// `task_mail_seq`; see `store::TASK_MAIL_SLACK`), so the scan does not grow with the
/// agent's history. The branches never yield the same message: `to_kind` differs, a cursor
/// is one per (agent, project), a message names one task and a task is either live or
/// closed. The human (`$1` NULL) matches no task: its rows are all written at send time.
///
/// The plan shape is pinned, as the candidates are few but the tables grow: each live task's
/// thread is read through its own index probe (the `OFFSET 0` keeps the lateral subquery from
/// being flattened into a join that may scan every task message), and the receipt check is a
/// probe per candidate (an `OFFSET 0` sublink is not turned into an anti-join, which may hash
/// every receipt). The watermark is a bind, not a subquery, so the planner sees how few
/// messages follow it.
macro_rules! pending_messages {
    ($wm:literal) => {
        concat!(
            "(SELECT m.* FROM agent_cursors c
                JOIN messages m ON m.to_kind = 'project' AND m.to_id = c.project_id
                               AND m.seq > c.acked_seq
               WHERE c.agent_id = $1::uuid
              UNION ALL
              SELECT m.* FROM tasks t
                CROSS JOIN LATERAL (SELECT * FROM messages m
                                     WHERE m.task_id = t.id AND m.to_kind = 'task' OFFSET 0) m
               WHERE t.status NOT IN ('done', 'cancelled')
                 AND (t.owner_agent_id = $1::uuid OR t.created_by_agent_id = $1::uuid)
              UNION ALL
              SELECT m.* FROM messages m
                JOIN tasks t ON t.id = m.task_id
               WHERE m.to_kind = 'task' AND m.seq > ",
            $wm,
            "::bigint
                 AND t.status IN ('done', 'cancelled')
                 AND (t.owner_agent_id = $1::uuid OR t.created_by_agent_id = $1::uuid)) m
             WHERE m.from_agent_id IS DISTINCT FROM $1::uuid
             AND NOT EXISTS (SELECT 1 FROM message_recipients r
                             WHERE r.message_id = m.id AND r.recipient_session_id IS NULL
                               AND (r.recipient_agent_id IS NOT DISTINCT FROM $1::uuid
                                    OR r.recipient_agent_id IN
                                       (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid))
                             OFFSET 0)"
        )
    };
}

/// The task-mail watermark of `agent` (`agents.task_mail_seq`), to bind into
/// `pending_messages!`; 0 (everything) for the human or an unknown agent.
pub(super) async fn task_mail_seq(
    conn: &mut PgConnection,
    agent: Option<Uuid>,
) -> StoreResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT task_mail_seq FROM agents WHERE id = $1")
            .bind(agent)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or(0),
    )
}

pub(super) async fn insert_message(
    conn: &mut PgConnection,
    m: &Message,
    token: Option<TokenId>,
) -> StoreResult<Message> {
    let token = crate::store::token_for(m.from, token);
    let live = live_message(&mut *conn, m).await?;
    let m = &live;
    let (from_agent, from_session) = m.from.ids();
    let (to_kind, to_id) = m.to.columns();
    // Task-thread posts share-lock the task row. This serializes them with guarded autonomy
    // transitions and the end-of-turn reminder's final progress check.
    if let Some(task) = m.task_id {
        sqlx::query("SELECT 1 FROM tasks WHERE id = $1 FOR SHARE")
            .bind(task.as_uuid())
            .fetch_optional(&mut *conn)
            .await?;
    }
    sqlx::query(
        "INSERT INTO messages
             (id, project_id, from_agent_id, from_session_id, token_id, to_kind, to_id, task_id,
              subject, body, importance, reply_to, created_at, kind, options)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(m.id.as_uuid())
    .bind(m.project_id.map(|p| p.as_uuid()))
    .bind(from_agent.map(|a| a.as_uuid()))
    .bind(from_session.map(|s| s.as_uuid()))
    .bind(token.map(|t| t.as_uuid()))
    .bind(to_kind)
    .bind(to_id)
    .bind(m.task_id.map(|t| t.as_uuid()))
    .bind(&m.subject)
    .bind(&m.body)
    .bind(m.importance.as_str())
    .bind(m.reply_to.map(|r| r.as_uuid()))
    .bind(m.created_at)
    .bind(m.kind.as_str())
    .bind(options_to(&m.options))
    .execute(&mut *conn)
    .await?;
    if let Some((agent, session)) = send_time_recipient(&m.to) {
        sqlx::query(
            "INSERT INTO message_recipients (message_id, recipient_agent_id, recipient_session_id)
             VALUES ($1, $2, $3)",
        )
        .bind(m.id.as_uuid())
        .bind(agent.map(|a| a.as_uuid()))
        .bind(session.map(|s| s.as_uuid()))
        .execute(&mut *conn)
        .await?;
    }
    let agent_post = from_agent.is_some() && matches!(m.to, Address::Task(_));
    if let Some(task) = m.task_id.filter(|_| agent_post) {
        // An agent's post in a thread of a task the human created is due to the human: its
        // row is written now, so the human's reads never look for posts without one.
        sqlx::query(
            "INSERT INTO message_recipients (message_id)
             SELECT $1::uuid WHERE EXISTS (SELECT 1 FROM tasks t
                                      WHERE t.id = $2 AND t.created_by_agent_id IS NULL)",
        )
        .bind(m.id.as_uuid())
        .bind(task.as_uuid())
        .execute(&mut *conn)
        .await?;
    }
    Ok(live)
}

/// `materialize` for the agent `agent`, then moves its task-mail watermark up to
/// `store::TASK_MAIL_SLACK` behind the newest task message seen before the insert.
pub(super) async fn materialize_for(
    conn: &mut PgConnection,
    agent: Option<Uuid>,
) -> StoreResult<()> {
    let (newest, watermark): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT (SELECT MAX(seq) FROM messages WHERE to_kind = 'task'),
                (SELECT task_mail_seq FROM agents WHERE id = $1)",
    )
    .bind(agent)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(concat!(
        "INSERT INTO message_recipients (message_id, recipient_agent_id)
         SELECT m.id, $1::uuid FROM ",
        pending_messages!("$2"),
        " ON CONFLICT ON CONSTRAINT message_recipients_unique DO NOTHING"
    ))
    .bind(agent)
    .bind(watermark.unwrap_or(0))
    .execute(&mut *conn)
    .await?;
    if let (Some(agent), Some(newest)) = (agent, newest) {
        // A watermark left behind only costs a longer scan, so a row another transaction
        // holds is skipped rather than waited for.
        sqlx::query(
            "UPDATE agents SET task_mail_seq = $2
              WHERE id = (SELECT id FROM agents WHERE id = $1 AND task_mail_seq < $2
                          FOR UPDATE SKIP LOCKED)",
        )
        .bind(agent)
        .bind(newest - crate::store::TASK_MAIL_SLACK)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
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
                      WHERE t.owner_session_id = s.id OR t.created_by_session_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM task_events e WHERE e.actor_session_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.from_session_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM message_recipients r
                          WHERE r.recipient_session_id = s.id OR r.acked_by_session_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM delegations d WHERE d.session_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM session_handoffs h
                          WHERE h.session_id = s.id OR h.to_session_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM pending_wakes p WHERE p.session_id = s.id)
         AND NOT EXISTS (SELECT 1 FROM task_workspaces w WHERE w.pin_session = s.id)
         AND NOT EXISTS (SELECT 1 FROM fleet_runs fr WHERE fr.session_id = s.id)"
    };
}

/// The guarded state change behind `Store::transition_task`, inside the caller's
/// transaction (which commits it, also when the guard did not match).
pub(super) async fn transition_in(
    conn: &mut PgConnection,
    req: &TransitionRequest,
    stage: Option<DeliveryStage>,
) -> StoreResult<Option<Transitioned>> {
    let from: Vec<&str> = req.from.iter().map(|s| s.as_str()).collect();
    let (keep_lease, lease) = match req.lease {
        LeaseUpdate::Keep => (true, None),
        LeaseUpdate::Clear => (false, None),
        LeaseUpdate::Set(t) => (false, Some(t)),
    };
    let plan_from: Option<Vec<&str>> = req
        .plan_from
        .as_ref()
        .map(|states| states.iter().map(|s| s.as_str()).collect());
    let block = req.block.clone().unwrap_or_default();
    let waiting = block.waiting_on.as_ref();
    // Finishing or cancelling may unblock and release other tasks (`unblock_done`).
    let finishing = matches!(req.to, Some(TaskStatus::Done | TaskStatus::Cancelled));
    // The lock order (see `TASK_LOCK`): before any row lock.
    // A move to the backlog checks for started children: under the lock a concurrent child
    // insert has committed before this statement takes its snapshot.
    if finishing
        || req.to == Some(TaskStatus::Backlog)
        || waiting.and_then(|w| w.task()).is_some()
        || is_subtask(conn, req.task).await?
    {
        task_lock(conn).await?;
    }
    // A decision on a named plan: lock the row first, then read the newest plan in a
    // statement of its own. Under READ COMMITTED a guard subquery inside the UPDATE would
    // keep the snapshot taken before it queued on the row lock, so a resubmission that
    // held the lock (and wrote a newer plan) would go unseen. The UPDATE then also
    // requires the version read under the lock, a guard on the row itself.
    let mut locked_version: Option<i64> = None;
    if let Some(plan) = req.latest_plan {
        let version: Option<i64> =
            sqlx::query_scalar("SELECT version FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(req.task.as_uuid())
                .fetch_optional(&mut *conn)
                .await?;
        let latest: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM messages WHERE task_id = $1 AND kind = 'plan'
              ORDER BY seq DESC LIMIT 1",
        )
        .bind(req.task.as_uuid())
        .fetch_optional(&mut *conn)
        .await?;
        if version.is_none() || latest != Some(plan.as_uuid()) {
            return Ok(None);
        }
        locked_version = version;
    }
    // Under the wait lock, this check sees every committed wait and every committed `done`.
    let until = block.until.unwrap_or(DependUntil::Merged);
    if let Some(target) = waiting.and_then(|w| w.task())
        && !wait_allowed(conn, req.task, target, until).await?
    {
        return Ok(None);
    }
    // The values an update replaces, read under the row lock the UPDATE then holds.
    let mut event = req.event.clone();
    if block.record_previous {
        let previous = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE id = $1 FOR UPDATE"
        ))
        .bind(req.task.as_uuid())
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
    let updated = sqlx::query(concat!(
        "UPDATE tasks
            SET status = COALESCE($1::text, status),
                plan_state = CASE WHEN $9::text = 'none' AND plan_state = 'approved'
                                  THEN plan_state ELSE COALESCE($9::text, plan_state) END,
                sanctioned = COALESCE($18::boolean, sanctioned),
                lease_expires_at = CASE WHEN $2 THEN lease_expires_at
                                        ELSE $3::timestamptz END,
                owner_session_id = CASE WHEN $4 THEN NULL ELSE owner_session_id END,
                owner_agent_id = CASE WHEN $4 THEN NULL ELSE owner_agent_id END,
                done_at = CASE WHEN COALESCE($1::text, status) = 'done' AND status <> 'done'
                               THEN $5
                               WHEN COALESCE($1::text, status) = 'done' THEN done_at
                               ELSE NULL END,
                acked_at = CASE WHEN COALESCE($1::text, status) <> 'done' THEN NULL
                                WHEN status <> 'done' AND ",
        top_acked!("$6"),
        " THEN $5
                                ELSE acked_at END,
                block_reason = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                    ELSE COALESCE($12::text, block_reason) END,
                blocked_at = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                  WHEN status <> 'blocked' THEN $5
                                  ELSE blocked_at END,
                waiting_kind = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                    WHEN $13 THEN $14::text ELSE waiting_kind END,
                waiting_task_id = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                       WHEN $13 THEN $15::uuid ELSE waiting_task_id END,
                waiting_text = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                    WHEN $13 THEN $16::text ELSE waiting_text END,
                waiting_until = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                     WHEN $13 THEN $21::text ELSE waiting_until END,
                unblock_text = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                    ELSE COALESCE($17::text, unblock_text) END,
                block_ask = CASE WHEN COALESCE($1::text, status) <> 'blocked' OR ($13 AND $14 <> 'human') THEN NULL
                                 WHEN $23 THEN $24::text ELSE block_ask END,
                block_options = CASE WHEN COALESCE($1::text, status) <> 'blocked' OR ($13 AND $14 <> 'human') THEN '[]'
                                     WHEN $23 THEN $25::text ELSE block_options END,
                block_question_revision = CASE WHEN $23 THEN GREATEST(block_question_revision + 1, $26::bigint) ELSE block_question_revision END,
                block_question_at = CASE WHEN COALESCE($1::text, status) <> 'blocked' OR ($13 AND $14 <> 'human') THEN NULL
                                         WHEN $23 THEN $27::timestamptz ELSE block_question_at END,
                delivery_stage = COALESCE($20::text, delivery_stage),
                plan_only = COALESCE($22::boolean, plan_only),
                version = version + 1, updated_at = $5
          WHERE id = $6
            AND NOT (COALESCE($22::boolean, plan_only)
                     AND COALESCE($1::text, status) = 'claimed')
            AND (COALESCE($1::text, status) <> 'backlog' OR status = 'backlog'
                 OR NOT EXISTS (SELECT 1 FROM tasks c
                                 WHERE c.parent_id = tasks.id
                                   AND c.status NOT IN ('backlog', 'done', 'cancelled')))
            AND status = ANY($7::text[])
            AND ($8::uuid IS NULL OR owner_session_id = $8)
            AND ($10::text[] IS NULL OR plan_state = ANY($10::text[]))
            AND ($11::bigint IS NULL OR version = $11)
            AND ($19::bigint IS NULL OR version = $19)
            AND ($28::bigint IS NULL OR lease_epoch = $28)
          RETURNING ",
        task_cols!()
    ))
    .bind(req.to.map(|s| s.as_str()))
    .bind(keep_lease)
    .bind(lease)
    .bind(req.clear_owner)
    .bind(req.now)
    .bind(req.task.as_uuid())
    .bind(&from)
    .bind(req.owner.map(|s| s.as_uuid()))
    .bind(req.plan_to.map(|s| s.as_str()))
    .bind(&plan_from)
    .bind(locked_version)
    .bind(&block.reason)
    .bind(waiting.is_some())
    .bind(waiting.map(|w| w.kind()))
    .bind(waiting.and_then(|w| w.task()).map(|t| t.as_uuid()))
    .bind(waiting.and_then(|w| w.text()))
    .bind(&block.unblock)
    .bind(req.sanctioned)
    .bind(req.version)
    .bind(stage.map(|st| st.as_str()))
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
    .bind(block.question_since)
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
    let children_complete = record_event_into(conn, &task, &event, req.token, &mut moved).await?;
    if req.archive_plans {
        sqlx::query(
            "UPDATE message_recipients
                SET acked_at = $1, delivered_at = COALESCE(delivered_at, $1)
              WHERE recipient_agent_id IS NULL AND recipient_session_id IS NULL
                AND acked_at IS NULL
                AND message_id IN (SELECT id FROM messages
                                    WHERE task_id = $2 AND kind = 'plan')",
        )
        .bind(req.now)
        .bind(req.task.as_uuid())
        .execute(&mut *conn)
        .await?;
    }
    // A new plan version settles its submitter's open quick-reply questions on the task.
    if let Some(m) = req.message.as_ref().filter(|m| m.kind == MessageKind::Plan)
        && let Actor::Agent(agent, _) = m.from
    {
        sqlx::query(
            "UPDATE message_recipients
                SET acked_at = $1, delivered_at = COALESCE(delivered_at, $1),
                    settled_note = 'Settled by plan version ' || (
                        SELECT COUNT(*) + 1 FROM messages WHERE task_id = $2 AND kind = 'plan')
              WHERE recipient_agent_id IS NULL AND recipient_session_id IS NULL
                AND acked_at IS NULL
                AND message_id IN (SELECT id FROM messages
                                    WHERE task_id = $2 AND kind = 'message'
                                      AND to_kind = 'human' AND from_agent_id = $3
                                      AND options IS NOT NULL)",
        )
        .bind(req.now)
        .bind(req.task.as_uuid())
        .bind(agent.as_uuid())
        .execute(&mut *conn)
        .await?;
    }
    // The human wins over a fleet run: closing or releasing the task ends its live run.
    if req.end_live_run {
        super::fleet::cancel_task_runs_in(conn, req.task, req.now).await?;
    }
    if let Some(message) = &req.message {
        insert_message(conn, message, req.token).await?;
    }
    // The task itself only when this transition finished or cancelled it (a cancelled
    // blocker releases what it blocked); then any `delivering` ancestor the parent rule
    // finished.
    let mut finished = Vec::new();
    if (req.to == Some(TaskStatus::Done) && task.status == TaskStatus::Done)
        || (req.to == Some(TaskStatus::Cancelled) && task.status == TaskStatus::Cancelled)
    {
        finished.push(task.clone());
    }
    finished.extend(moved.iter().cloned());
    let unblocked = unblock_done(
        conn,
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
    tx: &mut PgConnection,
    task: &Task,
    token: Option<TokenId>,
) -> StoreResult<()> {
    let token = crate::store::token_for(task.created_by, token);
    let (by_agent, by_session) = task.created_by.ids();
    sqlx::query(
        "INSERT INTO tasks
             (id, project_id, parent_id, title, body, status, owner_session_id,
              owner_agent_id, lease_expires_at, lease_epoch, lease_ttl_secs,
              eligible_harness, eligible_host, created_by_agent_id, created_by_session_id,
              token_id, created_at, updated_at, version, requires_plan, plan_state,
              sanctioned, request_depth, origin_task_id, request_chain,
              request_dedupe_key, delivery_stage, priority, rank, size, requirements_json,
              plan_only, docs, expected_prs)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                 $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, $31,
                 $32, $33, $34)",
    )
    .bind(task.id.as_uuid())
    .bind(task.project_id.as_uuid())
    .bind(task.parent_id.map(|p| p.as_uuid()))
    .bind(&task.title)
    .bind(&task.body)
    .bind(task.status.as_str())
    .bind(task.owner_session_id.map(|s| s.as_uuid()))
    .bind(task.owner_agent_id.map(|a| a.as_uuid()))
    .bind(task.lease_expires_at)
    .bind(task.lease_epoch)
    .bind(task.lease_ttl.map(|d| d.whole_seconds()))
    .bind(&task.eligibility.harness)
    .bind(&task.eligibility.host)
    .bind(by_agent.map(|a| a.as_uuid()))
    .bind(by_session.map(|s| s.as_uuid()))
    .bind(token.map(|t| t.as_uuid()))
    .bind(task.created_at)
    .bind(task.updated_at)
    .bind(task.version)
    .bind(task.requires_plan)
    .bind(task.plan_state.as_str())
    .bind(task.sanctioned)
    .bind(i64::from(task.request_depth))
    .bind(task.origin_task_id.map(|t| t.as_uuid()))
    .bind(sqlx::types::Json(
        task.request_chain
            .iter()
            .map(|p| p.as_uuid())
            .collect::<Vec<_>>(),
    ))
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
    .bind(sqlx::types::Json(
        serde_json::to_value(&task.requirements)
            .map_err(|e| StoreError::Corrupt(format!("task requirements: {e}")))?,
    ))
    .bind(task.plan_only)
    .bind(sqlx::types::Json(&task.docs))
    .bind(task.expected_prs)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Writes `blocked-by` links from the new task `task` to each of `blockers` (validated by the
/// caller: distinct, existing, not `task`), created at `at`; `TooManyLinks` when a blocker
/// would have more than `MAX_LINKS` links. The caller holds `TASK_LOCK`
/// (the links' foreign keys lock the blockers' rows).
pub(super) async fn insert_blocked_by(
    tx: &mut PgConnection,
    task: TaskId,
    blockers: &[(TaskId, DependUntil)],
    at: OffsetDateTime,
) -> StoreResult<()> {
    for (blocker, until) in blockers {
        sqlx::query(
            "INSERT INTO task_links (task_id, target_id, kind, created_at, until_stage)
             VALUES ($1, $2, 'blocked-by', $3, $4)",
        )
        .bind(task.as_uuid())
        .bind(blocker.as_uuid())
        .bind(at)
        .bind(until.as_str())
        .execute(&mut *tx)
        .await?;
        // The link limit, counted under `TASK_LOCK` (as `relate_tasks` counts it): the
        // caller's check ran without it. The error drops (rolls back) the transaction.
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_links WHERE task_id = $1 OR target_id = $1",
        )
        .bind(blocker.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        if n > i64::from(MAX_LINKS) {
            return Err(StoreError::TooManyLinks(*blocker));
        }
    }
    Ok(())
}

/// Writes a new task's rows (the task, its extra projects, its first event and message)
/// inside the caller's transaction.
pub(super) async fn write_task_rows(
    tx: &mut PgConnection,
    task: &Task,
    extra_projects: &[ProjectId],
    token: Option<TokenId>,
    event: &TaskEvent,
    first_message: &Message,
) -> StoreResult<()> {
    insert_task_row(&mut *tx, task, token).await?;
    for project in extra_projects {
        sqlx::query(
            "INSERT INTO task_projects (task_id, project_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(task.id.as_uuid())
        .bind(project.as_uuid())
        .execute(&mut *tx)
        .await?;
    }
    insert_event(&mut *tx, event, token).await?;
    insert_message(&mut *tx, first_message, token).await?;
    Ok(())
}

/// Inserts a token (server-level) with its key and a grant of the transaction's scope.
pub(super) async fn insert_token_row(
    c: &mut PgConnection,
    id: TokenId,
    label: &str,
    hash: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query("INSERT INTO tokens (id, label, hash, created_at) VALUES ($1, $2, $3, $4)")
        .bind(id.as_uuid())
        .bind(label)
        .bind(hash)
        .bind(now)
        .execute(&mut *c)
        .await?;
    write_token_scope(c, id.as_uuid(), hash, true, now).await
}

/// Writes token `id`'s key (when `keyed`: it is not revoked) and its grant of the
/// transaction's scope.
pub(super) async fn write_token_scope(
    c: &mut PgConnection,
    id: Uuid,
    hash: &str,
    keyed: bool,
    granted_at: OffsetDateTime,
) -> StoreResult<()> {
    if keyed {
        put_scope_key(c, ScopeKeyKind::Token, hash).await?;
    }
    sqlx::query(
        "INSERT INTO token_grants (token_id, scope_id, granted_at)
         VALUES ($1, axl_current_scope(), $2) ON CONFLICT (token_id, scope_id) DO NOTHING",
    )
    .bind(id)
    .bind(granted_at)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Maps `hash` of `kind` to the transaction's scope in `scope_keys`.
pub(super) async fn put_scope_key(
    c: &mut PgConnection,
    kind: ScopeKeyKind,
    hash: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO scope_keys (kind, hash, scope_id) VALUES ($1, $2, axl_current_scope())",
    )
    .bind(kind.as_str())
    .bind(hash)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Removes the key `hash` of `kind` from `scope_keys`.
pub(super) async fn drop_scope_key(
    c: &mut PgConnection,
    kind: ScopeKeyKind,
    hash: &str,
) -> StoreResult<()> {
    sqlx::query("DELETE FROM scope_keys WHERE kind = $1 AND hash = $2")
        .bind(kind.as_str())
        .bind(hash)
        .execute(&mut *c)
        .await?;
    Ok(())
}
