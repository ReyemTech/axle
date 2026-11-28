//! `Store` on Postgres (native `uuid` and `timestamptz`).

use async_trait::async_trait;
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::{PgConnection, PgPool, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use std::sync::LazyLock;

use super::{
    AddProjectsRequest, AttemptQuery, CiWrite, CiWritten, ClaimAttempt, ClaimRequest,
    CompleteRequest, Completed, DeliveringRow, EditRequest, Finished, InFlight, InboxFilter,
    InsertParentRequest, LeaseUpdate, LinkOutcome, LinkPrRequest, LinkedTransition, MessageReceipt,
    MoveRequest, Moved, NewEnrollment, NewTaskPr, NewToken, PR_TITLE_MAX, ParentInserted,
    ParentMove, ParentState, ParentStep, PollOutcome, PrSnapshot, Priced, Pricer, ProjectsAdded,
    Recipient, RelateRequest, Related, RepriceRow, RequestAdmission, RequestInsert, Reservation,
    ReviewWrite, SignalInsert, StageMove, StageMoved, StagesApplied, Store, StoreError,
    StoreResult, StoredUsage, StoredWorkspace, TaskFilter, TaskInsert, TaskOrder, TaskScope,
    TransitionRequest, Transitioned, UnblockRule, Unblocked, UsageBatch, UsageCounts, UsageFilter,
    UsageGroup, UsageRow, UsageWritten, WorkspaceWrite, block_previous_payload, cap_chars,
    child_event, children_complete_event, ci_changed_event, claim_event, closes_child,
    completion_event, edit_payload, eligible, enrollment_token_label, finished_by, like_pattern,
    link_applies, link_refusal, marked_done_event, move_delivers, options_from, options_to,
    parent_above_rows, parent_move_event, pr_linked_event, pr_unlinked_event, projects_added_note,
    projects_added_payload, push_moved, recompute_parent, related_payload, send_time_recipient,
    stage_delivered_event, stage_reached_event, stages_delivered_event, stages_from_json,
    stages_to_json, to_u32, unblocked_records, workspace_change, workspace_payload,
};
use crate::delivery::stages::{ChildState, CompletionTarget, STAGE_RANK_SQL, completion_target};
use crate::domain::{
    Actor, Address, Adoption, Agent, AgentId, BlockDetail, CiState, DeliverySignal, DeliveryStage,
    Eligibility, Enrollment, EnrollmentId, EnrollmentStatus, GithubHealth, HealthState, Importance,
    InboxItem, Message, MessageId, Project, ProjectDelivery, ProjectId, ProjectWakeSettings,
    ServerSettings, Session, SessionId, Task, TaskEvent, TaskEventKind, TaskId, TaskLink, TaskPr,
    TaskStageRow, TaskStatus, TokenId, TokenInfo, TurnState, UsageId, WaitingOn, WakeAttempt,
    WakeChannel, Workspace,
};
use crate::settings::{SettingEvent, SettingScope, StoredSetting};

pub struct PostgresStore {
    pool: PgPool,
}

impl PostgresStore {
    /// Connects to `url` and runs migrations.
    pub async fn connect(url: &str) -> StoreResult<Self> {
        Self::from_pool(PgPoolOptions::new().connect(url).await?).await
    }

    /// Wraps an existing pool (e.g. one with a test `search_path`) and runs migrations.
    pub async fn from_pool(pool: PgPool) -> StoreResult<Self> {
        sqlx::migrate!("migrations/postgres").run(&pool).await?;
        Ok(Self { pool })
    }
}

fn project_from(row: &PgRow) -> StoreResult<Project> {
    Ok(Project {
        id: row.try_get::<Uuid, _>("id")?.into(),
        key: row.try_get("key")?,
        display_name: row.try_get("display_name")?,
        created_at: row.try_get("created_at")?,
        local_host: row.try_get("local_host")?,
        adopt_key: row.try_get("adopt_key")?,
    })
}

/// The columns `project_from` reads (a macro so queries can `concat!` it statically).
macro_rules! project_cols {
    () => {
        "id, key, display_name, created_at, local_host, adopt_key"
    };
}

/// Moves everything of project `src` into `dst` and leaves `src` as a redirect row
/// (`merged_into`, key `merged/<id>`). An agent of `src` whose host and harness `dst`
/// already has is folded into that agent; the others move with their cursors.
///
/// **Rule:** every write that stores a project or agent id resolves `merged_into` (the
/// `live_*` helpers, or `COALESCE` in the statement) inside the transaction that stores it:
/// messages (project, project and agent recipients, sender), tasks (project, participating
/// projects, creator), claims and owners, event actors, agents' home projects and cursors,
/// sessions. Every write transaction takes `MERGE_LOCK` shared as its first statement (see
/// `begin`), and an adoption takes it exclusively (then `TASK_LOCK`) before it reads
/// anything, so a write's resolution and its insert never straddle a merge.
async fn merge_project(
    c: &mut PgConnection,
    src: Uuid,
    dst: Uuid,
    now: OffsetDateTime,
) -> StoreResult<()> {
    // First, while every cursor still points at `src`, give each of its agents a recipient
    // row for every project or task message still due to it: once messages and cursors move
    // (or an agent is folded into one whose cursor is further on), `seq > acked_seq` would
    // no longer find them, and unread mail would vanish. The target's agents (the survivors
    // of any fold) get theirs too, while each is still a separate recipient: "already has a
    // receipt" is per original recipient, so one agent's acked copy never stands in for
    // another's pending one.
    let agents: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM agents WHERE project_id = $1 OR project_id = $2")
            .bind(src)
            .bind(dst)
            .fetch_all(&mut *c)
            .await?;
    for agent in agents {
        materialize_for(&mut *c, Some(agent)).await?;
    }
    for sql in [
        "UPDATE tasks SET project_id = $2 WHERE project_id = $1",
        "DELETE FROM task_projects WHERE project_id = $1
           AND task_id IN (SELECT task_id FROM task_projects WHERE project_id = $2)",
        "UPDATE task_projects SET project_id = $2 WHERE project_id = $1",
        "UPDATE messages SET project_id = $2 WHERE project_id = $1",
        "UPDATE messages SET to_id = $2 WHERE to_kind = 'project' AND to_id = $1",
    ] {
        sqlx::query(sql)
            .bind(src)
            .bind(dst)
            .execute(&mut *c)
            .await?;
    }
    // A participating project that is now the lead project is not listed twice.
    sqlx::query(
        "DELETE FROM task_projects tp USING tasks t
         WHERE t.id = tp.task_id AND tp.project_id = t.project_id",
    )
    .execute(&mut *c)
    .await?;

    let pairs = sqlx::query(
        "SELECT a.id AS from_id, b.id AS to_id FROM agents a
           LEFT JOIN agents b ON b.project_id = $2 AND b.host = a.host AND b.harness = a.harness
          WHERE a.project_id = $1",
    )
    .bind(src)
    .bind(dst)
    .fetch_all(&mut *c)
    .await?;
    for row in pairs {
        let from: Uuid = row.try_get("from_id")?;
        let to: Option<Uuid> = row.try_get("to_id")?;
        let Some(to) = to else {
            sqlx::query("UPDATE agents SET project_id = $2 WHERE id = $1")
                .bind(from)
                .bind(dst)
                .execute(&mut *c)
                .await?;
            // Its due mail is materialised above; like a new agent of `dst`, it starts after
            // the newest message rather than inheriting `dst`'s history.
            sqlx::query(
                "UPDATE agent_cursors
                    SET project_id = $2,
                        acked_seq = (SELECT COALESCE(MAX(seq), 0) FROM messages)
                  WHERE agent_id = $1 AND project_id = $3",
            )
            .bind(from)
            .bind(dst)
            .bind(src)
            .execute(&mut *c)
            .await?;
            continue;
        };
        for sql in [
            // The folded id keeps resolving to the survivor (and so do ids folded into it).
            "UPDATE agents SET merged_into = $2 WHERE id = $1 OR merged_into = $1",
            // Live state follows the survivor: running sessions, and who holds or created a
            // task (what claims and thread delivery check). History and mail are never
            // rewritten: task events, messages and receipts keep the folded id, which reads
            // resolve through `agents.merged_into` (labels, the survivor's inbox).
            "UPDATE sessions SET agent_id = $2 WHERE agent_id = $1",
            "UPDATE tasks SET owner_agent_id = $2 WHERE owner_agent_id = $1",
            "UPDATE tasks SET created_by_agent_id = $2 WHERE created_by_agent_id = $1",
        ] {
            sqlx::query(sql)
                .bind(from)
                .bind(to)
                .execute(&mut *c)
                .await?;
        }
        sqlx::query("DELETE FROM agent_cursors WHERE agent_id = $1")
            .bind(from)
            .execute(&mut *c)
            .await?;
    }
    sqlx::query("DELETE FROM agent_cursors WHERE project_id = $1")
        .bind(src)
        .execute(&mut *c)
        .await?;
    merge_delivery(&mut *c, src, dst).await?;
    carry_settings(&mut *c, src, dst, now).await?;
    for sql in [
        "UPDATE project_aliases SET project_id = $2 WHERE project_id = $1",
        "UPDATE projects SET merged_into = $2 WHERE merged_into = $1",
        "UPDATE projects SET key = 'merged/' || id::text, merged_into = $2, local_host = NULL,
                local_folder = NULL, adopt_key = NULL
         WHERE id = $1",
    ] {
        sqlx::query(sql)
            .bind(src)
            .bind(dst)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// Moves the folded project `src`'s settings to `dst` (both scopes are project ids): a key
/// `dst` does not set takes `src`'s value, a key both set keeps `dst`'s. Each change is
/// recorded (actor `merge`): every `src` row as cleared there, every carried row as set on
/// `dst`. Runs inside the adoption, under `MERGE_LOCK` exclusive.
async fn carry_settings(
    c: &mut PgConnection,
    src: Uuid,
    dst: Uuid,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let (src, dst) = (src.to_string(), dst.to_string());
    sqlx::query(
        "INSERT INTO setting_events (scope, key, value, previous, at, actor)
         SELECT $1, key, NULL::jsonb, value, $2, 'merge' FROM settings WHERE scope = $1 ORDER BY key",
    )
    .bind(&src)
    .bind(now)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "INSERT INTO setting_events (scope, key, value, previous, at, actor)
         SELECT $2, s.key, s.value, NULL::jsonb, $3, 'merge' FROM settings s
          WHERE s.scope = $1
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope = $2 AND d.key = s.key)
          ORDER BY s.key",
    )
    .bind(&src)
    .bind(&dst)
    .bind(now)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "UPDATE settings s SET scope = $2
          WHERE s.scope = $1
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope = $2 AND d.key = s.key)",
    )
    .bind(&src)
    .bind(&dst)
    .execute(&mut *c)
    .await?;
    sqlx::query("DELETE FROM settings WHERE scope = $1")
        .bind(&src)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// The `scope` column value for `scope`, a project resolved to its survivor; `None` for an
/// unknown project.
async fn setting_scope(c: &mut PgConnection, scope: SettingScope) -> StoreResult<Option<String>> {
    match scope {
        SettingScope::User => Ok(Some(scope.db_key())),
        SettingScope::Project(p) => {
            let live: Option<Uuid> =
                sqlx::query_scalar("SELECT COALESCE(merged_into, id) FROM projects WHERE id = $1")
                    .bind(p.as_uuid())
                    .fetch_optional(&mut *c)
                    .await?;
            Ok(live.map(|u| u.to_string()))
        }
    }
}

fn json_of(s: &str) -> StoreResult<serde_json::Value> {
    serde_json::from_str(s).map_err(|e| StoreError::Corrupt(format!("setting value: {e}")))
}

/// Serialises settings writes with each other (taken after `MERGE_LOCK` shared), so the
/// previous value each change records is exact even when two first writes of a key race.
const SETTINGS_LOCK: i64 = 0x6178_6c5f_7365_7474; // "axl_sett"

/// Reads agent columns, optionally prefixed (`a_id`, ...) for joined rows.
fn agent_from(row: &PgRow, p: &str) -> StoreResult<Agent> {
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

fn session_from(row: &PgRow) -> StoreResult<Session> {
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
    })
}

fn opt_id<T: From<Uuid>>(row: &PgRow, col: &str) -> StoreResult<Option<T>> {
    Ok(row.try_get::<Option<Uuid>, _>(col)?.map(Into::into))
}

fn parse_text<T: std::str::FromStr<Err = String>>(s: &str) -> StoreResult<T> {
    s.parse().map_err(StoreError::Corrupt)
}

fn attempt_from(row: &PgRow) -> StoreResult<WakeAttempt> {
    Ok(WakeAttempt {
        id: row.try_get("id")?,
        kind: parse_text(row.try_get("kind")?)?,
        trigger: parse_text(row.try_get("trigger")?)?,
        task_id: opt_id(row, "task_id")?,
        session_id: opt_id(row, "session_id")?,
        from_agent_id: opt_id(row, "from_agent_id")?,
        runner_id: row.try_get("runner_id")?,
        run_id: row.try_get("run_id")?,
        outcome: parse_text(row.try_get("outcome")?)?,
        detail: row.try_get("detail")?,
        pr_url: row.try_get("pr_url")?,
        at: row.try_get("created_at")?,
    })
}

fn task_from(row: &PgRow) -> StoreResult<Task> {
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
    })
}

fn block_from(row: &PgRow) -> StoreResult<Option<BlockDetail>> {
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
    }))
}

/// The columns `delivery_from` reads (`stages` as JSON text).
macro_rules! delivery_cols {
    () => {
        "project_id, stages::text AS stages, repo, github_enabled, release_source, tag_pattern,
         deploy_source, required_environment, updated_at"
    };
}

fn delivery_from(row: &PgRow) -> StoreResult<ProjectDelivery> {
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

/// `merge_project`'s delivery part (see the SQLite store's `merge_delivery`): the survivor
/// keeps its own stage settings, or takes the folded project's stages when it has none; PR
/// links, signals, versions and the webhook follow, the survivor's own winning a clash.
async fn merge_delivery(c: &mut PgConnection, src: Uuid, dst: Uuid) -> StoreResult<()> {
    let folded = sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE project_id = $1"
    ))
    .bind(src)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()?;
    let survivor_has: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM project_delivery WHERE project_id = $1)")
            .bind(dst)
            .fetch_one(&mut *c)
            .await?;
    if let Some(from) = folded
        && !survivor_has
    {
        let project = sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE id = $1"
        ))
        .bind(dst)
        .fetch_one(&mut *c)
        .await?;
        let project = project_from(&project)?;
        let d = ProjectDelivery {
            stages: from.stages,
            ..ProjectDelivery::defaults(&project, from.updated_at)
        };
        upsert_delivery(&mut *c, &d).await?;
    }
    for sql in [
        "DELETE FROM project_delivery WHERE project_id = $1",
        "UPDATE task_prs SET project_id = $2 WHERE project_id = $1",
        "UPDATE delivery_signals
            SET project_id = $2,
                delivery_id = CASE WHEN delivery_id IN (SELECT d.delivery_id
                                                          FROM delivery_signals d
                                                         WHERE d.project_id = $2
                                                           AND d.delivery_id IS NOT NULL)
                                   THEN NULL ELSE delivery_id END
          WHERE project_id = $1",
        "DELETE FROM delivery_versions WHERE project_id = $1
           AND version IN (SELECT version FROM delivery_versions WHERE project_id = $2)",
        "UPDATE delivery_versions SET project_id = $2 WHERE project_id = $1",
        "DELETE FROM delivery_hooks WHERE project_id = $1
           AND EXISTS (SELECT 1 FROM delivery_hooks WHERE project_id = $2)",
        "UPDATE delivery_hooks SET project_id = $2 WHERE project_id = $1",
        "DELETE FROM github_health WHERE scope = $1::text",
    ] {
        sqlx::query(sql)
            .bind(src)
            .bind(dst)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// Writes the project's delivery settings row (insert or replace).
async fn upsert_delivery(c: &mut PgConnection, d: &ProjectDelivery) -> StoreResult<()> {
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

/// The project's stored delivery settings.
async fn delivery_of(
    conn: &mut PgConnection,
    project: ProjectId,
) -> StoreResult<Option<ProjectDelivery>> {
    sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE project_id = $1"
    ))
    .bind(project.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()
}

/// A row's `delivery_stage`.
fn opt_stage(row: &PgRow) -> StoreResult<Option<DeliveryStage>> {
    row.try_get::<Option<&str>, _>("delivery_stage")?
        .map(parse_text)
        .transpose()
}

fn event_from(row: &PgRow) -> StoreResult<TaskEvent> {
    let payload: Option<&str> = row.try_get("payload")?;
    Ok(TaskEvent {
        id: row.try_get("id")?,
        task_id: row.try_get::<Uuid, _>("task_id")?.into(),
        at: row.try_get("created_at")?,
        actor: Actor::from_ids(
            opt_id(row, "actor_agent_id")?,
            opt_id(row, "actor_session_id")?,
        ),
        kind: parse_text(row.try_get("kind")?)?,
        note: row.try_get("note")?,
        payload: payload
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| StoreError::Corrupt(format!("event payload: {e}")))?,
    })
}

/// The task's stored workspace, as `workspace_change` reads it (row-locked: the caller holds
/// the task row, so this waits on no other task write).
async fn stored_workspace(
    c: &mut PgConnection,
    task: TaskId,
) -> StoreResult<Option<StoredWorkspace>> {
    let row = sqlx::query(
        "SELECT host, path, branch, explicit, pin_session FROM task_workspaces
          WHERE task_id = $1 FOR UPDATE",
    )
    .bind(task.as_uuid())
    .fetch_optional(&mut *c)
    .await?;
    row.map(|r| {
        Ok(StoredWorkspace {
            host: r.try_get("host")?,
            path: r.try_get("path")?,
            branch: r.try_get("branch")?,
            explicit: r.try_get("explicit")?,
            pin_session: r.try_get::<Option<Uuid>, _>("pin_session")?.map(Into::into),
        })
    })
    .transpose()
}

async fn insert_event(
    conn: &mut PgConnection,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<()> {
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
    Ok(())
}

/// The `WHERE` shared by `list_tasks` and `count_tasks` (everything but the `after` cursor).
/// `$5` is top_level, `$6` the done mode (`any`/`unseen`/`auto`), `$7` its `since`, `$8` the
/// title LIKE pattern (backslash escapes).
macro_rules! task_where {
    () => {
        "($1::uuid IS NULL OR project_id = $1
                    OR EXISTS (SELECT 1 FROM task_projects tp
                               WHERE tp.task_id = tasks.id AND tp.project_id = $1))
               AND ($2::text IS NULL OR status = $2)
               AND ($3::uuid IS NULL OR owner_agent_id = $3)
               AND ($4::uuid IS NULL OR parent_id = $4)
               AND (NOT $5::bool OR parent_id IS NULL)
               AND (status <> 'done' OR $6::text = 'any'
                    OR (acked_at IS NULL
                        AND (($6::text = 'unseen' AND done_at >= $7::timestamptz)
                             OR ($6::text = 'auto' AND done_at < $7::timestamptz))))
               AND ($8::text IS NULL OR title ILIKE $8 ESCAPE '\\')"
    };
}

/// The rule under which the running task `t` takes a new parent above it for a new subtask
/// (see `Store::insert_parent_above`), on top of being `claimed` or `blocked`: held, no
/// subtasks, never moved under a new parent, and work of its own (a `message` post by its
/// owning agent after that agent first claimed it, or a linked pull request).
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
                            AND w.pin_session = t.owner_session_id))"
    };
}

/// Task columns as a literal, so queries stay static SQL.
macro_rules! task_cols {
    () => {
        "id, project_id, parent_id, title, body, status, owner_session_id, owner_agent_id,
         lease_expires_at, lease_epoch, lease_ttl_secs, eligible_harness, eligible_host,
         created_by_agent_id, created_by_session_id, created_at, updated_at, version,
         requires_plan, plan_state, done_at, acked_at, block_reason, blocked_at, waiting_kind,
         waiting_task_id, waiting_text, unblock_text, sanctioned, request_depth,
         origin_task_id, request_chain, request_dedupe_key, delivery_stage"
    };
}

/// `SET` assignments that empty a task's block detail (a literal, so queries stay static).
macro_rules! clear_block {
    () => {
        "block_reason = NULL, blocked_at = NULL, waiting_kind = NULL, waiting_task_id = NULL,
         waiting_text = NULL, unblock_text = NULL"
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
const TASK_LOCK: i64 = 0x6178_6c5f_7761_6974; // "axl_wait"

/// Serialises adoption (a project merge) with every other write: writes hold it shared
/// for their whole transaction, taken first (before `TASK_LOCK` and any row lock); an
/// adoption holds it exclusively. See `merge_project`'s rule.
const MERGE_LOCK: i64 = 0x6178_6c5f_6d72_6765; // "axl_mrge"

/// A write transaction: `MERGE_LOCK` shared, before anything else.
async fn begin(pool: &PgPool) -> StoreResult<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(MERGE_LOCK)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// The project `id` now is: itself, or the project a merge folded it into.
async fn live_project(c: &mut PgConnection, id: ProjectId) -> StoreResult<ProjectId> {
    let live: Uuid =
        sqlx::query_scalar("SELECT COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)")
            .bind(id.as_uuid())
            .fetch_one(&mut *c)
            .await?;
    Ok(live.into())
}

/// The agent `id` now is: itself, or the agent a merge folded it into.
async fn live_agent(c: &mut PgConnection, id: AgentId) -> StoreResult<AgentId> {
    let live: Uuid =
        sqlx::query_scalar("SELECT COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)")
            .bind(id.as_uuid())
            .fetch_one(&mut *c)
            .await?;
    Ok(live.into())
}

async fn live_actor(c: &mut PgConnection, actor: Actor) -> StoreResult<Actor> {
    Ok(match actor {
        Actor::Agent(a, s) => Actor::Agent(live_agent(c, a).await?, s),
        Actor::Human => Actor::Human,
    })
}

/// `task` with every project and agent id it stores resolved (see `merge_project`'s rule):
/// its project, its creator, and the projects of its request chain.
async fn live_task(c: &mut PgConnection, task: &Task) -> StoreResult<Task> {
    let mut live = task.clone();
    live.project_id = live_project(c, task.project_id).await?;
    live.created_by = live_actor(c, task.created_by).await?;
    for p in &mut live.request_chain {
        *p = live_project(c, *p).await?;
    }
    Ok(live)
}

/// `m` with every project and agent id it stores resolved (see `merge_project`'s rule).
async fn live_message(c: &mut PgConnection, m: &Message) -> StoreResult<Message> {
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

async fn task_lock(conn: &mut PgConnection) -> StoreResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(TASK_LOCK)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Whether `task` is a subtask (its writes lock its parent too). `parent_id` only ever changes
/// from NULL to a parent, in `move_task` under `TASK_LOCK`; a write that read "top-level"
/// just before a move commits and then follows the new parent can lock the parent without
/// `TASK_LOCK`. That narrow window can at worst make Postgres abort one of two deadlocked
/// writes (an error the caller may retry), never corrupt state.
async fn is_subtask(conn: &mut PgConnection, task: TaskId) -> StoreResult<bool> {
    Ok(
        sqlx::query_scalar::<_, Option<Uuid>>("SELECT parent_id FROM tasks WHERE id = $1")
            .bind(task.as_uuid())
            .fetch_optional(&mut *conn)
            .await?
            .flatten()
            .is_some(),
    )
}

/// Whether `task` may wait on `target` (see `BlockWrite`): the target exists and is not
/// closed, is neither the task nor one of its ancestors, and the chain of tasks the target
/// waits on never reaches `task`.
async fn wait_allowed(conn: &mut PgConnection, task: TaskId, target: TaskId) -> StoreResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = $1
                                              AND status NOT IN ('done', 'cancelled'))
            AND $1 <> $2
            AND $1 NOT IN (WITH RECURSIVE anc(id) AS (
                               SELECT parent_id FROM tasks WHERE id = $2 AND parent_id IS NOT NULL
                               UNION
                               SELECT t.parent_id FROM tasks t JOIN anc ON t.id = anc.id
                                WHERE t.parent_id IS NOT NULL)
                           SELECT id FROM anc)
            AND $2 NOT IN (WITH RECURSIVE chain(id) AS (
                               SELECT $1::uuid
                               UNION
                               SELECT t.waiting_task_id FROM tasks t JOIN chain ON t.id = chain.id
                                WHERE t.status = 'blocked' AND t.waiting_kind = 'task'
                                  AND t.waiting_task_id IS NOT NULL)
                           SELECT id FROM chain)",
    )
    .bind(target.as_uuid())
    .bind(task.as_uuid())
    .fetch_one(&mut *conn)
    .await?)
}

/// `done` just became done: applies `rule` to every blocked task waiting on it. The caller
/// holds `TASK_LOCK`, taken before its first row lock.
async fn unblock_waiting(
    conn: &mut PgConnection,
    done: &Task,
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
         ORDER BY created_at, id FOR UPDATE"
    ))
    .bind(done.id.as_uuid())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let mut out = Vec::with_capacity(waiting.len());
    for dep in waiting {
        let live: bool = match dep.owner_session_id {
            Some(s) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM sessions
                                     WHERE id = $1 AND last_heartbeat_at >= $2)",
                )
                .bind(s.as_uuid())
                .bind(rule.live_since)
                .fetch_one(&mut *conn)
                .await?
            }
            None => false,
        };
        let row = if live {
            sqlx::query(concat!(
                "UPDATE tasks SET status = 'claimed', lease_expires_at = $1, ",
                clear_block!(),
                ", version = version + 1, updated_at = $2
                 WHERE id = $3 AND status = 'blocked' RETURNING ",
                task_cols!()
            ))
            .bind(now + dep.lease_ttl.unwrap_or(rule.default_ttl))
            .bind(now)
            .bind(dep.id.as_uuid())
            .fetch_optional(&mut *conn)
            .await?
        } else {
            sqlx::query(concat!(
                "UPDATE tasks SET status = 'open', owner_session_id = NULL, owner_agent_id = NULL,
                        lease_expires_at = NULL, plan_state = 'none', ",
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
        let (event, note) = unblocked_records(&task, done, !live, actor, now);
        record_event(&mut *conn, &task, &event, token).await?;
        insert_message(&mut *conn, &note, token).await?;
        out.push(Unblocked { task, note });
    }
    Ok(out)
}

/// Applies `rule` (when given) to the waiting tasks of each task in `tasks` that is `done`:
/// the tasks one write made `done` (the task itself, the `delivering` parents it finished).
async fn unblock_done(
    conn: &mut PgConnection,
    tasks: &[Task],
    now: OffsetDateTime,
    actor: Actor,
    token: Option<TokenId>,
    rule: Option<UnblockRule>,
) -> StoreResult<Vec<Unblocked>> {
    let Some(rule) = rule else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for done in tasks.iter().filter(|t| t.status == TaskStatus::Done) {
        out.extend(unblock_waiting(&mut *conn, done, now, actor, token, rule).await?);
    }
    Ok(out)
}

/// Appends `event` to the task's history, then runs the parent rule up the tree (see
/// `parent_step`). Runs inside the transaction of the task's change. Returns the task on
/// which this change recorded `children_complete` (it closed that task's last open child):
/// the parent, or an ancestor the parent rule finished its way up to.
async fn record_event(
    conn: &mut PgConnection,
    task: &Task,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<Option<TaskId>> {
    record_event_into(conn, task, event, token, &mut Vec::new()).await
}

/// `record_event`, adding to `moved` every ancestor the parent rule changed. A parent the
/// rule moved records its own event, which runs the rule for the grandparent in turn. Locks
/// are always taken child first, then parent, so concurrent changes up one tree queue rather
/// than deadlock.
async fn record_event_into(
    conn: &mut PgConnection,
    task: &Task,
    event: &TaskEvent,
    token: Option<TokenId>,
    moved: &mut Vec<Task>,
) -> StoreResult<Option<TaskId>> {
    insert_event(conn, event, token).await?;
    let (mut child, mut source) = (task.clone(), event.clone());
    while let Some(parent) = child.parent_id {
        match parent_step(conn, &child, parent, &source, token).await? {
            ParentStep::Unchanged => break,
            ParentStep::ChildrenComplete(updated) => {
                if let Some(p) = updated {
                    push_moved(moved, p);
                }
                return Ok(Some(parent));
            }
            ParentStep::Moved(p, ev) => {
                insert_event(conn, &ev, token).await?;
                push_moved(moved, p.clone());
                (child, source) = (p, ev);
            }
        }
    }
    Ok(None)
}

/// The parent rule for one change (`source`) of `child`: bubbles the event into the parent's
/// thread; a `delivering` parent then follows its children (`recompute_parent`: forward to
/// the minimum stage, or `done`); otherwise the last child closing records
/// `children_complete` and moves a `claimed` parent to `review`.
///
/// The parent row is locked first, before anything references it (the event insert takes a
/// shared key lock on it, and two children each holding one while waiting for the exclusive
/// lock would deadlock), and the children, stages and PR are read in statements of their own
/// after the lock: a concurrent change of a sibling either committed before (and is seen) or
/// queues on this lock and runs the rule again after this commit.
async fn parent_step(
    conn: &mut PgConnection,
    child: &Task,
    parent: TaskId,
    source: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<ParentStep> {
    let Some(row) = sqlx::query(
        "SELECT status, delivery_stage, project_id FROM tasks WHERE id = $1 FOR UPDATE",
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

/// The parent rule's forward-only stage move. Binds: at, id, stage, stage rank.
static PARENT_STAGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks SET delivery_stage = $3, version = version + 1, updated_at = $1
          WHERE id = $2 AND status = 'delivering' AND {STAGE_RANK_SQL} < $4::int4
          RETURNING {}",
        task_cols!()
    )
});

/// `unlink_pr`'s guarded clear: the task's own stage (its `task_stages`, read after the row
/// lock) must be before `merged`. Binds: at, id.
const UNLINK_SQL: &str = concat!(
    "UPDATE tasks SET delivery_stage = NULL, version = version + 1, updated_at = $1
      WHERE id = $2 AND status NOT IN ('done', 'cancelled', 'delivering')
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

/// `recompute_parent` applied to the `delivering` task `parent` (shown at `stage`, its row
/// locked by the caller), for the change `source`: the row as moved and the event recording
/// the move (not yet appended), or `None` when it stays. The PR, own stage (its
/// `task_stages`, see `ParentState`), stages and children are read in statements of their
/// own after the lock.
async fn follow_children(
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
        ParentMove::Done => sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = $1, version = version + 1, updated_at = $1
              WHERE id = $2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(source.at)
        .bind(parent.as_uuid()),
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
async fn own_stage(conn: &mut PgConnection, task: TaskId) -> StoreResult<Option<DeliveryStage>> {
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
async fn project_stages(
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
async fn child_states(conn: &mut PgConnection, parent: TaskId) -> StoreResult<Vec<ChildState>> {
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
         checked_at, mergeable, review_state, review_comment_cursor, review_cursor"
    };
}

fn pr_from(row: &PgRow) -> StoreResult<TaskPr> {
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
    })
}

async fn pr_of(conn: &mut PgConnection, task: TaskId) -> StoreResult<Option<TaskPr>> {
    sqlx::query(concat!(
        "SELECT ",
        pr_cols!(),
        " FROM task_prs WHERE task_id = $1"
    ))
    .bind(task.as_uuid())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(pr_from)
    .transpose()
}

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
async fn insert_pr(conn: &mut PgConnection, task: &Task, pr: &NewTaskPr) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT DO NOTHING",
    )
    .bind(task.id.as_uuid())
    .bind(task.project_id.as_uuid())
    .bind(&pr.repo)
    .bind(pr.number)
    .bind(&pr.url)
    .bind(pr.linked_by.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Records that the task reached `stage` at `at`, once.
async fn insert_stage(
    conn: &mut PgConnection,
    task: TaskId,
    stage: DeliveryStage,
    at: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO task_stages (task_id, stage, reached_at) VALUES ($1, $2, $3)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
    .bind(task.as_uuid())
    .bind(stage.as_str())
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Locks and reads the task row.
async fn task_locked(conn: &mut PgConnection, id: TaskId) -> StoreResult<Option<Task>> {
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

/// `link_pr` inside its transaction, holding `TASK_LOCK`, after locking the task; the caller
/// commits only `Linked` / `Relinked`.
async fn link_locked(conn: &mut PgConnection, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
    let Some(task) = task_locked(conn, req.task).await? else {
        return Ok(LinkOutcome::NotFound);
    };
    let existing = pr_of(conn, task.id).await?;
    let own = own_stage(conn, task.id).await?;
    if let Some(refused) = link_refusal(&task, existing.as_ref(), own, req) {
        return Ok(refused);
    }
    if let Some(owner) = pr_owner(conn, &req.pr, task.id).await? {
        return Ok(LinkOutcome::TakenBy(owner));
    }
    if existing.is_some() {
        sqlx::query("DELETE FROM task_prs WHERE task_id = $1")
            .bind(task.id.as_uuid())
            .execute(&mut *conn)
            .await?;
    }
    if !insert_pr(conn, &task, &req.pr).await? {
        // Another task linked it since the check above (and has committed).
        return match pr_owner(conn, &req.pr, task.id).await? {
            Some(owner) => Ok(LinkOutcome::TakenBy(owner)),
            None => Err(StoreError::Corrupt(format!("PR {} conflicts", req.pr.url))),
        };
    }
    let updated = sqlx::query(concat!(
        "UPDATE tasks SET delivery_stage = COALESCE(delivery_stage, 'in_pr'),
                version = version + 1, updated_at = $1
          WHERE id = $2
          RETURNING ",
        task_cols!()
    ))
    .bind(req.now)
    .bind(task.id.as_uuid())
    .fetch_one(&mut *conn)
    .await?;
    let mut updated = task_from(&updated)?;
    insert_stage(conn, task.id, DeliveryStage::InPr, req.now).await?;
    let event = pr_linked_event(task.id, &req.pr.url, existing.as_ref(), req.actor, req.now);
    record_event(conn, &updated, &event, req.token).await?;
    if updated.status == TaskStatus::Delivering {
        // A delivering parent now also follows its own PR (forward only); its row is locked.
        let moved = follow_children(
            conn,
            task.id,
            task.project_id,
            updated.delivery_stage,
            &event,
        )
        .await?;
        if let Some((p, ev)) = moved {
            record_event(conn, &p, &ev, req.token).await?;
            updated = p;
        }
    }
    Ok(match existing {
        None => LinkOutcome::Linked(updated),
        Some(previous) => LinkOutcome::Relinked {
            task: updated,
            previous,
        },
    })
}

/// `advance_stage`'s forward-only move of a task the parent rule does not drive: writes the
/// stage and, when `deliver` (a delivering leaf at the last stage), finishes the task.
/// Binds: at, id, stage, stage rank, deliver.
static ADVANCE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks
            SET delivery_stage = $3,
                status = CASE WHEN $5::boolean AND status = 'delivering' THEN 'done'
                              ELSE status END,
                done_at = CASE WHEN $5::boolean AND status = 'delivering' THEN $1
                               ELSE done_at END,
                version = version + 1, updated_at = $1
          WHERE id = $2 AND status NOT IN ('done', 'cancelled') AND {STAGE_RANK_SQL} < $4::int4
          RETURNING {}",
        task_cols!()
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
    sqlx::query(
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
    .await?;
    Ok(())
}

/// `advance_stage` inside its transaction; the caller commits only `Some`. The task row is
/// locked first (a racing move waits here and then misses the guard), before the parent rule
/// locks its parent.
async fn advance_locked(conn: &mut PgConnection, m: &StageMove) -> StoreResult<Option<StageMoved>> {
    let Some(task) = task_locked(conn, m.task).await? else {
        return Ok(None);
    };
    // Forward only, against the task's own stage (see `ParentState`), read after the lock.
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
    let delivered = updated.status == TaskStatus::Done;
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
            children_complete = children_complete.or(closed);
            updated = p;
        }
    }
    let ancestors: Vec<Task> = moved.into_iter().filter(|t| t.id != updated.id).collect();
    let mut finished = vec![updated.clone()];
    finished.extend(ancestors.iter().cloned());
    let unblocked = unblock_done(conn, &finished, m.now, m.actor, m.token, m.unblock).await?;
    Ok(Some(StageMoved {
        delivered: updated.status == TaskStatus::Done,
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
    if !eligible(&previous, &extra, c) {
        return Ok(ClaimAttempt {
            previous: Some(previous),
            eligible: false,
            claimed: None,
        });
    }

    let claimed = sqlx::query(concat!(
        "UPDATE tasks
            SET owner_session_id = $2, owner_agent_id = $3,
                status = CASE WHEN status = 'open' AND requires_plan THEN 'planning'
                              WHEN status = 'planning' THEN 'planning'
                              ELSE 'claimed' END,
                plan_state = CASE WHEN status = 'open' AND requires_plan THEN 'drafting'
                                  ELSE plan_state END,
                lease_expires_at = CASE WHEN status = 'planning' AND plan_state = 'submitted'
                                        THEN NULL ELSE $4 END,
                lease_epoch = lease_epoch + 1, version = version + 1, updated_at = $5, ",
        clear_block!(),
        "
          WHERE id = $1
            AND (status = 'open'
                 OR (status IN ('claimed', 'planning') AND lease_expires_at < $5)
                 OR (status IN ('claimed', 'planning', 'blocked', 'review') AND owner_agent_id = $3
                     AND (owner_session_id = $2
                          OR NOT EXISTS (SELECT 1 FROM sessions s
                                          WHERE s.id = tasks.owner_session_id
                                            AND s.last_heartbeat_at >= $6))))
          RETURNING ",
        task_cols!()
    ))
    .bind(task.as_uuid())
    .bind(c.session.as_uuid())
    .bind(c.agent.as_uuid())
    .bind(req.lease_until(&previous))
    .bind(req.now)
    .bind(req.live_since)
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()?;

    if let Some(task) = &claimed {
        record_event(conn, task, &claim_event(&previous, req), Some(c.token)).await?;
    }
    Ok(ClaimAttempt {
        previous: Some(previous),
        eligible: true,
        claimed,
    })
}

/// Message columns (alias `m`) as a literal, so queries stay static SQL.
macro_rules! message_cols {
    () => {
        "m.id, m.project_id, m.from_agent_id, m.from_session_id, m.to_kind, m.to_id, m.task_id,
         m.subject, m.body, m.importance, m.reply_to, m.created_at, m.kind, m.options"
    };
}

/// Recipient rows belonging to `$1` agent / `$2` session: the agent's own rows, or the
/// session's. For the human both are NULL, which matches only the human's rows.
macro_rules! owned_rows {
    () => {
        "((recipient_session_id IS NULL
           AND (recipient_agent_id IS NOT DISTINCT FROM $1::uuid
                OR recipient_agent_id IN
                   (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid)))
          OR (recipient_agent_id IS NULL AND recipient_session_id = $2::uuid))"
    };
}

/// `owned_rows` (alias `r`) joined to `messages m`, minus agent rows for mail the agent sent
/// itself. An agent's rows include those of agents folded into it by a project merge, which
/// are never rewritten: "its own mail" compares the stored sender with the row's own
/// recipient, and when two of its rows hold one message only one is listed (its own row
/// first, else the lowest id), so mail still unread on either stays unread.
macro_rules! inbox_rows {
    () => {
        concat!(
            owned_rows!(),
            " AND (r.recipient_session_id IS NOT NULL
                   OR m.from_agent_id IS DISTINCT FROM r.recipient_agent_id)
              AND NOT (r.recipient_session_id IS NULL AND EXISTS (
                  SELECT 1 FROM message_recipients r2
                   WHERE r2.message_id = r.message_id AND r2.acked_at IS NULL
                     AND r2.recipient_session_id IS NULL
                     AND r2.recipient_agent_id IS DISTINCT FROM r.recipient_agent_id
                     AND (r2.recipient_agent_id = $1::uuid
                          OR (r.recipient_agent_id IS DISTINCT FROM $1::uuid
                              AND r2.recipient_agent_id < r.recipient_agent_id
                              AND r2.recipient_agent_id IN
                                  (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid)))))"
        )
    };
}

/// Project / task messages (alias `m`) due to `$1` (agent, or NULL for the human) that it has
/// no row for yet: broadcasts to its home project after its cursor, and posts in threads of
/// tasks it owns or created. Never its own mail. A row of an agent folded into `$1` counts as
/// its row: a fold moves task ownership and creation to the survivor, and a post the folded
/// agent already acked must not come back unread. A delivery that was separately due to the
/// survivor is not hidden: the merge gives it its own row before the fold.
macro_rules! pending_messages {
    () => {
        "m.from_agent_id IS DISTINCT FROM $1::uuid
         AND ((m.to_kind = 'project'
               AND EXISTS (SELECT 1 FROM agent_cursors c
                           WHERE c.agent_id = $1::uuid AND c.project_id = m.to_id
                             AND m.seq > c.acked_seq))
              OR (m.to_kind = 'task'
                  AND EXISTS (SELECT 1 FROM tasks t
                              WHERE t.id = m.task_id
                                AND (t.owner_agent_id = $1::uuid
                                     OR t.created_by_agent_id IS NOT DISTINCT FROM $1::uuid))))
         AND NOT EXISTS (SELECT 1 FROM message_recipients r
                         WHERE r.message_id = m.id AND r.recipient_session_id IS NULL
                           AND (r.recipient_agent_id IS NOT DISTINCT FROM $1::uuid
                                OR r.recipient_agent_id IN
                                   (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid)))"
    };
}

fn message_from(row: &PgRow) -> StoreResult<Message> {
    Ok(Message {
        id: row.try_get::<Uuid, _>("id")?.into(),
        project_id: opt_id(row, "project_id")?,
        from: Actor::from_ids(
            opt_id(row, "from_agent_id")?,
            opt_id(row, "from_session_id")?,
        ),
        to: Address::from_columns(row.try_get("to_kind")?, row.try_get("to_id")?)
            .map_err(StoreError::Corrupt)?,
        subject: row.try_get("subject")?,
        body: row.try_get("body")?,
        importance: parse_text(row.try_get("importance")?)?,
        task_id: opt_id(row, "task_id")?,
        reply_to: opt_id(row, "reply_to")?,
        created_at: row.try_get("created_at")?,
        kind: parse_text(row.try_get("kind")?)?,
        options: options_from(row.try_get("options")?)?,
    })
}

async fn insert_message(
    conn: &mut PgConnection,
    m: &Message,
    token: Option<TokenId>,
) -> StoreResult<Message> {
    let live = live_message(&mut *conn, m).await?;
    let m = &live;
    let (from_agent, from_session) = m.from.ids();
    let (to_kind, to_id) = m.to.columns();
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
    Ok(live)
}

/// `(agent, session)` bind values of a recipient.
fn recipient_binds(to: Recipient) -> (Option<Uuid>, Option<Uuid>) {
    let (agent, session) = to.ids();
    (agent.map(|a| a.as_uuid()), session.map(|s| s.as_uuid()))
}

/// Gives the recipient a row for every project / task message now due to it.
async fn materialize(conn: &mut PgConnection, to: Recipient) -> StoreResult<()> {
    let (agent, _) = recipient_binds(to);
    materialize_for(conn, agent).await
}

/// `materialize` for the agent `agent`.
async fn materialize_for(conn: &mut PgConnection, agent: Option<Uuid>) -> StoreResult<()> {
    sqlx::query(concat!(
        "INSERT INTO message_recipients (message_id, recipient_agent_id)
         SELECT m.id, $1::uuid FROM messages m WHERE ",
        pending_messages!(),
        " ON CONFLICT ON CONSTRAINT message_recipients_unique DO NOTHING"
    ))
    .bind(agent)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Runs an `UPDATE` (binds `$1` agent, `$2` session, `$3` now, `$4` message ids) on the
/// recipient's rows after materialising them; returns the rows changed.
async fn update_owned(
    pool: &PgPool,
    to: Recipient,
    ids: &[MessageId],
    now: OffsetDateTime,
    sql: &'static str,
) -> StoreResult<u64> {
    let (agent, session) = recipient_binds(to);
    let ids: Vec<Uuid> = ids.iter().map(|i| i.as_uuid()).collect();
    let mut tx = begin(pool).await?;
    materialize(&mut tx, to).await?;
    let changed = sqlx::query(sql)
        .bind(agent)
        .bind(session)
        .bind(now)
        .bind(&ids)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(changed)
}

/// Session columns (alias `s`) as a literal, so queries stay static SQL.
macro_rules! session_cols {
    () => {
        "s.id, s.agent_id, s.token_id, s.started_at, s.last_heartbeat_at, s.last_tool_call_at,
         s.turn_state, s.turn_state_at, s.wake_channel, s.wake_task_id, s.wake_until,
         s.last_woken_at, s.run_id"
    };
}

fn token_from(row: &PgRow) -> StoreResult<TokenInfo> {
    Ok(TokenInfo {
        id: row.try_get::<Uuid, _>("id")?.into(),
        label: row.try_get("label")?,
        created_at: row.try_get("created_at")?,
        last_used_at: row.try_get("last_used_at")?,
        revoked_at: row.try_get("revoked_at")?,
    })
}

/// The columns `enrollment_from` reads (a macro so queries can `concat!` it statically).
macro_rules! enrollment_cols {
    () => {
        "id, kind, label, host, status, token_id, created_at, expires_at, approved_at, requester_ip"
    };
}

fn enrollment_from(row: &PgRow) -> StoreResult<Enrollment> {
    Ok(Enrollment {
        id: row.try_get::<Uuid, _>("id")?.into(),
        kind: parse_text(row.try_get("kind")?)?,
        label: row.try_get("label")?,
        host: row.try_get("host")?,
        status: parse_text(row.try_get("status")?)?,
        token_id: opt_id(row, "token_id")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        approved_at: row.try_get("approved_at")?,
        requester_ip: row.try_get("requester_ip")?,
    })
}

/// Reports the state of a device enrollment that could not be consumed.
fn poll_state(e: &Enrollment, now: OffsetDateTime) -> PollOutcome {
    match e.status {
        EnrollmentStatus::Consumed | EnrollmentStatus::Expired => PollOutcome::Expired,
        _ if e.expires_at <= now => PollOutcome::Expired,
        EnrollmentStatus::Denied => PollOutcome::Denied,
        EnrollmentStatus::Pending | EnrollmentStatus::Approved => PollOutcome::Pending,
    }
}

/// The guarded `from_status -> consumed` move shared by codes and device polls, inside the
/// caller's transaction (the guarded UPDATE takes the row lock, so a racing request re-checks
/// the guard after the winner commits and finds nothing). Only when it returns a row is the
/// token inserted and linked (the label comes from that row), so a lost race creates nothing.
async fn consume_row(
    tx: &mut PgConnection,
    kind: &str,
    from_status: &str,
    secret_hash: &str,
    host: Option<&str>,
    now: OffsetDateTime,
    token: &NewToken<'_>,
) -> StoreResult<Option<Enrollment>> {
    let Some(row) = sqlx::query(concat!(
        "UPDATE enrollments SET status = 'consumed', host = COALESCE($1, host)
         WHERE secret_hash = $2 AND kind = $3 AND status = $4 AND expires_at > $5
         RETURNING ",
        enrollment_cols!()
    ))
    .bind(host)
    .bind(secret_hash)
    .bind(kind)
    .bind(from_status)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let mut e = enrollment_from(&row)?;
    sqlx::query("INSERT INTO tokens (id, label, hash, created_at) VALUES ($1, $2, $3, $4)")
        .bind(token.id.as_uuid())
        .bind(enrollment_token_label(&e))
        .bind(token.hash)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE enrollments SET token_id = $1 WHERE id = $2")
        .bind(token.id.as_uuid())
        .bind(e.id.as_uuid())
        .execute(&mut *tx)
        .await?;
    e.token_id = Some(token.id);
    Ok(Some(e))
}

/// The guarded state change behind `Store::transition_task`, inside the caller's
/// transaction (which commits it, also when the guard did not match).
async fn transition_in(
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
    let finishing = req.unblock.is_some() && req.to == Some(TaskStatus::Done);
    // The lock order (see `TASK_LOCK`): before any row lock.
    if finishing || waiting.and_then(|w| w.task()).is_some() || is_subtask(conn, req.task).await? {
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
    if let Some(target) = waiting.and_then(|w| w.task())
        && !wait_allowed(conn, req.task, target).await?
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
                plan_state = COALESCE($9::text, plan_state),
                sanctioned = COALESCE($18::boolean, sanctioned),
                lease_expires_at = CASE WHEN $2 THEN lease_expires_at
                                        ELSE $3::timestamptz END,
                owner_session_id = CASE WHEN $4 THEN NULL ELSE owner_session_id END,
                owner_agent_id = CASE WHEN $4 THEN NULL ELSE owner_agent_id END,
                done_at = CASE WHEN COALESCE($1::text, status) = 'done' AND status <> 'done'
                               THEN $5
                               WHEN COALESCE($1::text, status) = 'done' THEN done_at
                               ELSE NULL END,
                acked_at = CASE WHEN COALESCE($1::text, status) = 'done' THEN acked_at
                                ELSE NULL END,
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
                unblock_text = CASE WHEN COALESCE($1::text, status) <> 'blocked' THEN NULL
                                    ELSE COALESCE($17::text, unblock_text) END,
                delivery_stage = COALESCE($20::text, delivery_stage),
                version = version + 1, updated_at = $5
          WHERE id = $6
            AND status = ANY($7::text[])
            AND ($8::uuid IS NULL OR owner_session_id = $8)
            AND ($10::text[] IS NULL OR plan_state = ANY($10::text[]))
            AND ($11::bigint IS NULL OR version = $11)
            AND ($19::bigint IS NULL OR version = $19)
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
    if let Some(message) = &req.message {
        insert_message(conn, message, req.token).await?;
    }
    // The task itself only when this transition finished it; then any `delivering` ancestor
    // the parent rule finished.
    let mut finished = Vec::new();
    if req.to == Some(TaskStatus::Done) && task.status == TaskStatus::Done {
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

#[async_trait]
impl Store for PostgresStore {
    async fn ping(&self) -> StoreResult<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    async fn insert_token(
        &self,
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
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn use_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>> {
        let id: Option<Uuid> = sqlx::query_scalar(
            "UPDATE tokens SET last_used_at = $1 WHERE hash = $2 AND revoked_at IS NULL
             RETURNING id",
        )
        .bind(now)
        .bind(hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(id.map(Into::into))
    }

    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        let found: Option<Uuid> = sqlx::query_scalar(
            "UPDATE tokens SET revoked_at = COALESCE(revoked_at, $1) WHERE id = $2 RETURNING id",
        )
        .bind(now)
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        found.map(|_| ()).ok_or(StoreError::NotFound("token"))
    }

    async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        sqlx::query(
            "SELECT id, label, created_at, last_used_at, revoked_at FROM tokens
             ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(token_from)
        .collect()
    }

    async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()> {
        let mut tx = begin(&self.pool).await?;
        sqlx::query(
            "UPDATE enrollments SET status = 'expired'
             WHERE status IN ('pending', 'approved') AND expires_at <= $1",
        )
        .bind(e.now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM enrollments WHERE expires_at < $1")
            .bind(e.now - Duration::days(1))
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO enrollments (id, kind, secret_hash, user_code_hash, label, host, status,
                                      created_at, expires_at, requester_ip)
             VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8, $9)",
        )
        .bind(e.id.as_uuid())
        .bind(e.kind.as_str())
        .bind(e.secret_hash)
        .bind(e.user_code_hash)
        .bind(e.label)
        .bind(e.host)
        .bind(e.now)
        .bind(e.expires_at)
        .bind(e.requester_ip)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn consume_code(
        &self,
        secret_hash: &str,
        host: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<Option<Enrollment>> {
        let mut tx = begin(&self.pool).await?;
        let enrollment = consume_row(
            &mut tx,
            "code",
            "pending",
            secret_hash,
            Some(host),
            now,
            token,
        )
        .await?;
        tx.commit().await?;
        Ok(enrollment)
    }

    async fn device_by_user_code(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments
             WHERE user_code_hash = $1 AND kind = 'device' AND status = 'pending'
               AND expires_at > $2"
        ))
        .bind(user_code_hash)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(enrollment_from)
        .transpose()
    }

    async fn decide_device(
        &self,
        id: EnrollmentId,
        approve: bool,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        let (status, approved_at) = if approve {
            ("approved", Some(now))
        } else {
            ("denied", None)
        };
        sqlx::query(concat!(
            "UPDATE enrollments SET status = $1, approved_at = $2
             WHERE id = $3 AND kind = 'device' AND status = 'pending' AND expires_at > $4
             RETURNING ",
            enrollment_cols!()
        ))
        .bind(status)
        .bind(approved_at)
        .bind(id.as_uuid())
        .bind(now)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(enrollment_from)
        .transpose()
    }

    async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        let mut tx = begin(&self.pool).await?;
        if let Some(e) =
            consume_row(&mut tx, "device", "approved", secret_hash, None, now, token).await?
        {
            tx.commit().await?;
            return Ok(PollOutcome::Consumed(e));
        }
        let row = sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments WHERE secret_hash = $1 AND kind = 'device'"
        ))
        .bind(secret_hash)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(row) = row else {
            return Ok(PollOutcome::Expired);
        };
        let e = enrollment_from(&row)?;
        Ok(poll_state(&e, now))
    }

    async fn cancel_enrollment(&self, id: EnrollmentId, now: OffsetDateTime) -> StoreResult<bool> {
        let found: Option<Uuid> = sqlx::query_scalar(
            "UPDATE enrollments SET status = 'denied'
             WHERE id = $1 AND status = 'pending' AND expires_at > $2
             RETURNING id",
        )
        .bind(id.as_uuid())
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    async fn list_pending_enrollments(&self, now: OffsetDateTime) -> StoreResult<Vec<Enrollment>> {
        sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments
             WHERE status = 'pending' AND expires_at > $1
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(now)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(enrollment_from)
        .collect()
    }

    async fn insert_outbox(
        &self,
        kind: &str,
        project: Option<ProjectId>,
        payload: &serde_json::Value,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO outbox (kind, project_id, payload, created_at, published_at)
             VALUES ($1, $2, $3::jsonb, $4, $4)",
        )
        .bind(kind)
        .bind(project.map(|p| p.as_uuid()))
        .bind(payload.to_string())
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        if let Some(p) = self.get_project_by_key(key).await? {
            return Ok(p);
        }
        sqlx::query(
            "INSERT INTO projects (id, key, display_name, created_at) VALUES ($1, $2, $3, $4)
             ON CONFLICT (key) DO NOTHING",
        )
        .bind(ProjectId::new().as_uuid())
        .bind(key)
        .bind(display_name)
        .bind(now)
        .execute(&self.pool)
        .await?;
        self.get_project_by_key(key)
            .await?
            .ok_or(StoreError::NotFound("project"))
    }

    async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE id = COALESCE(
                 (SELECT id FROM projects WHERE key = $1 AND merged_into IS NULL),
                 (SELECT project_id FROM project_aliases WHERE key = $1
                   ORDER BY created_at DESC, id DESC LIMIT 1))"
        ))
        .bind(key)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>> {
        // A merged project's id resolves to the project it was merged into.
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE merged_into IS NULL ORDER BY key"
        ))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(project_from)
        .collect()
    }

    async fn local_project(
        &self,
        host: &str,
        folder: &str,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        if let Some(p) = self.find_local_project(host, folder).await? {
            return Ok(p);
        }
        let adopted: Option<Uuid> = sqlx::query_scalar(
            "SELECT project_id FROM project_aliases WHERE local_host = $1 AND local_folder = $2
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(host)
        .bind(folder)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(id) = adopted {
            return self
                .get_project(id.into())
                .await?
                .ok_or(StoreError::NotFound("project"));
        }
        // The plain key first; if another project has it, the folder-suffixed one. Either
        // insert may lose a race to the same folder, which the lookup below then finds.
        for candidate in [key.to_string(), super::suffixed_local_key(key, folder)] {
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at, local_host, local_folder)
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
            )
            .bind(ProjectId::new().as_uuid())
            .bind(&candidate)
            .bind(display_name)
            .bind(now)
            .bind(host)
            .bind(folder)
            .execute(&self.pool)
            .await?;
            if let Some(p) = self.find_local_project(host, folder).await? {
                return Ok(p);
            }
        }
        Err(StoreError::NotFound("project"))
    }

    async fn find_local_project(&self, host: &str, folder: &str) -> StoreResult<Option<Project>> {
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE local_host = $1 AND local_folder = $2 AND merged_into IS NULL"
        ))
        .bind(host)
        .bind(folder)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE projects SET adopt_key = $1
             WHERE id = $2 AND local_folder IS NOT NULL AND key <> $1
               AND adopt_key IS DISTINCT FROM $1",
        )
        .bind(key)
        .bind(id.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn adopt_project(
        &self,
        id: ProjectId,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Adoption> {
        let src = id.as_uuid();
        // Exclusive: no write is mid-transaction, none starts until this commits (the rule
        // at `merge_project`); then the task lock order, as it moves many task rows.
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MERGE_LOCK)
            .execute(&mut *tx)
            .await?;
        task_lock(&mut tx).await?;
        let row = sqlx::query(
            "SELECT key, local_host, local_folder, adopt_key FROM projects
             WHERE id = $1 AND merged_into IS NULL AND local_folder IS NOT NULL
               AND adopt_key IS NOT NULL
             FOR UPDATE",
        )
        .bind(src)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("project"))?;
        let old_key: String = row.try_get("key")?;
        let host: String = row.try_get("local_host")?;
        let folder: String = row.try_get("local_folder")?;
        let new_key: String = row.try_get("adopt_key")?;
        let target: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM projects WHERE key = $1 AND merged_into IS NULL AND id <> $2",
        )
        .bind(&new_key)
        .bind(src)
        .fetch_optional(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO project_aliases (id, key, project_id, local_host, local_folder, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(ProjectId::new().as_uuid())
        .bind(&old_key)
        .bind(target.unwrap_or(src))
        .bind(&host)
        .bind(&folder)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let Some(dst) = target else {
            sqlx::query(
                "UPDATE projects SET key = $1, display_name = $2, local_host = NULL,
                        local_folder = NULL, adopt_key = NULL
                 WHERE id = $3",
            )
            .bind(&new_key)
            .bind(display_name)
            .bind(src)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            let p = self
                .get_project(id)
                .await?
                .ok_or(StoreError::NotFound("project"))?;
            return Ok(Adoption::Renamed(p));
        };
        merge_project(&mut tx, src, dst, now).await?;
        tx.commit().await?;
        let p = self
            .get_project(dst.into())
            .await?
            .ok_or(StoreError::NotFound("project"))?;
        Ok(Adoption::Merged(p))
    }

    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()> {
        let done = sqlx::query("UPDATE projects SET display_name = $1 WHERE id = $2")
            .bind(display_name)
            .bind(id.as_uuid())
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("project"));
        }
        Ok(())
    }

    async fn get_project_delivery(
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
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(delivery_from)
        .transpose()
    }

    async fn list_project_delivery(&self) -> StoreResult<Vec<ProjectDelivery>> {
        sqlx::query(concat!(
            "SELECT ",
            delivery_cols!(),
            " FROM project_delivery ORDER BY project_id"
        ))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(delivery_from)
        .collect()
    }

    async fn set_project_delivery(
        &self,
        d: &ProjectDelivery,
        token: Option<TokenId>,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<StagesApplied> {
        let mut tx = begin(&self.pool).await?;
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

        // Lock order: every child change locks the child, then its parent (`parent_step`).
        // Locking the delivering rows in one statement would take parents first and deadlock
        // against that, so they are locked one by one, children before parents, all before
        // any is changed (a change here locks parents in turn, which are then held already).
        // Parent links never change, so the order read without locks stays valid.
        let candidates: Vec<Uuid> = sqlx::query_scalar(DELIVERING_LEAF_FIRST_SQL)
            .bind(d.project_id.as_uuid())
            .fetch_all(&mut *tx)
            .await?;
        let mut delivering = Vec::new();
        for id in candidates {
            let still: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM tasks WHERE id = $1 AND status = 'delivering' FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            delivering.extend(still.map(TaskId::from));
        }
        let (mut moved, mut finished) = (Vec::new(), Vec::new());
        for id in delivering {
            let state = DeliveringRow {
                task: id,
                stage: own_stage(&mut tx, id).await?,
                has_pr: pr_of(&mut tx, id).await?.is_some(),
                children: child_states(&mut tx, id).await?,
            };
            if !finished_by(&d.stages, &state) {
                continue;
            }
            let done = sqlx::query(concat!(
                "UPDATE tasks
                    SET status = 'done', done_at = $1, version = version + 1, updated_at = $1
                  WHERE id = $2 AND status = 'delivering'
                  RETURNING ",
                task_cols!()
            ))
            .bind(d.updated_at)
            .bind(state.task.as_uuid())
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(task_from)
            .transpose()?;
            if let Some(task) = done {
                let event = stages_delivered_event(task.id, d);
                push_moved(&mut moved, task.clone());
                // This task's own ancestor moves, so each is announced with the change that
                // made it (siblings finished together share one `updated_at`).
                let mut ancestors = Vec::new();
                let closed =
                    record_event_into(&mut tx, &task, &event, token, &mut ancestors).await?;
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
        let unblocked =
            unblock_done(&mut tx, &moved, d.updated_at, Actor::Human, token, unblock).await?;
        tx.commit().await?;
        Ok(StagesApplied {
            moved,
            finished,
            unblocked,
        })
    }

    async fn link_pr(&self, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): a subtask's link locks its parent too, and a
        // delivering parent's link may move its own parent.
        task_lock(&mut tx).await?;
        let outcome = link_locked(&mut tx, req).await?;
        if matches!(
            outcome,
            LinkOutcome::Linked(_) | LinkOutcome::Relinked { .. }
        ) {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(outcome)
    }

    async fn link_pr_and_transition(
        &self,
        link: &LinkPrRequest,
        req: &TransitionRequest,
    ) -> StoreResult<LinkedTransition> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`), as for `link_pr`: the link may lock a parent, and
        // the transition may unblock waiting tasks.
        task_lock(&mut tx).await?;
        let outcome = link_locked(&mut tx, link).await?;
        if !link_applies(&outcome) {
            tx.rollback().await?;
            return Ok(LinkedTransition::LinkRefused(outcome));
        }
        let Some(transitioned) = transition_in(&mut tx, req, None).await? else {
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

    async fn unlink_pr(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): a subtask's unlink locks its parent too.
        task_lock(&mut tx).await?;
        // Then the row, so the PR read below is the one the guarded update applies to.
        if task_locked(&mut tx, task).await?.is_none() {
            tx.rollback().await?;
            return Ok(None);
        }
        let Some(previous) = pr_of(&mut tx, task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let updated = sqlx::query(UNLINK_SQL)
            .bind(now)
            .bind(task.as_uuid())
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(task_from)
            .transpose()?;
        let Some(updated) = updated else {
            tx.rollback().await?;
            return Ok(None);
        };
        sqlx::query("DELETE FROM task_prs WHERE task_id = $1")
            .bind(task.as_uuid())
            .execute(&mut *tx)
            .await?;
        let event = pr_unlinked_event(task, &previous, actor, now);
        record_event(&mut tx, &updated, &event, token).await?;
        tx.commit().await?;
        Ok(Some(previous))
    }

    async fn task_pr(&self, task: TaskId) -> StoreResult<Option<TaskPr>> {
        let mut conn = self.pool.acquire().await?;
        pr_of(&mut conn, task).await
    }

    async fn task_prs(&self, tasks: &[TaskId]) -> StoreResult<Vec<TaskPr>> {
        let ids: Vec<Uuid> = tasks.iter().map(|t| t.as_uuid()).collect();
        sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE task_id = ANY($1) ORDER BY task_id::text"
        ))
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(pr_from)
        .collect()
    }

    async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        let mut rows = sqlx::query(
            "SELECT task_id, stage, reached_at, implied, signal_id, detail::text AS detail
               FROM task_stages WHERE task_id = $1",
        )
        .bind(task.as_uuid())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(stage_row_from)
        .collect::<StoreResult<Vec<_>>>()?;
        rows.sort_by_key(|r| r.stage);
        Ok(rows)
    }

    async fn complete_task(&self, req: &CompleteRequest) -> StoreResult<Option<Completed>> {
        let t = &req.transition;
        let mut tx = begin(&self.pool).await?;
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
            has_pr = insert_pr(&mut tx, &task, link).await?;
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
        let Some(transitioned) = transition_in(&mut tx, &finish, stage).await? else {
            // Nothing applies, the link included.
            tx.rollback().await?;
            return Ok(None);
        };
        if let Some(link) = linked {
            insert_stage(&mut tx, task.id, DeliveryStage::InPr, t.now).await?;
            let event = pr_linked_event(task.id, &link.url, None, t.event.actor, t.now);
            insert_event(&mut tx, &event, t.token).await?;
        }
        tx.commit().await?;
        Ok(Some(Completed {
            transitioned,
            target,
        }))
    }

    async fn advance_stage(&self, m: &StageMove) -> StoreResult<Option<StageMoved>> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): finishing a task locks the tasks waiting on it.
        task_lock(&mut tx).await?;
        let moved = advance_locked(&mut tx, m).await?;
        if moved.is_some() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(moved)
    }

    async fn mark_delivered(
        &self,
        task: TaskId,
        actor: Actor,
        token: Option<TokenId>,
        now: OffsetDateTime,
        unblock: Option<UnblockRule>,
    ) -> StoreResult<Option<Transitioned>> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): finishing a task locks the tasks waiting on it.
        task_lock(&mut tx).await?;
        // The guarded update locks the task row before the parent rule locks its parent.
        let done = sqlx::query(concat!(
            "UPDATE tasks
                SET status = 'done', done_at = $1, version = version + 1, updated_at = $1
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
        tx.commit().await?;
        Ok(Some(Transitioned {
            task: done,
            children_complete,
            unblocked,
            ancestors: moved,
        }))
    }

    async fn insert_signal(&self, s: &DeliverySignal) -> StoreResult<SignalInsert> {
        let mut tx = begin(&self.pool).await?;
        let done = sqlx::query(
            "INSERT INTO delivery_signals
                 (id, project_id, kind, source, version, sha, environment, url, delivery_id,
                  outcome, matched, received_at)
             VALUES ($1, COALESCE((SELECT merged_into FROM projects WHERE id = $2), $2), $3, $4,
                     $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (project_id, delivery_id) WHERE delivery_id IS NOT NULL DO NOTHING",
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

    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT etag FROM github_cache WHERE key = $1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()> {
        let mut tx = begin(&self.pool).await?;
        sqlx::query(
            "INSERT INTO github_cache (key, etag, fetched_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET etag = excluded.etag,
                                             fetched_at = excluded.fetched_at",
        )
        .bind(key)
        .bind(etag)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn delivery_in_flight(&self) -> StoreResult<Vec<InFlight>> {
        let mut conn = self.pool.acquire().await?;
        let rows = sqlx::query(
            "SELECT t.id AS id,
                    (SELECT MAX(s.reached_at) FROM task_stages s WHERE s.task_id = t.id)
                        AS waiting_since
               FROM tasks t
               JOIN task_prs p ON p.task_id = t.id
               JOIN project_delivery d ON d.project_id = t.project_id
              WHERE t.status NOT IN ('done', 'cancelled')
                AND p.number IS NOT NULL
                AND d.stages <> '[]'::jsonb AND d.github_enabled AND d.repo IS NOT NULL",
        )
        .fetch_all(&mut *conn)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = row.try_get::<Uuid, _>("id")?.into();
            let waiting: Option<OffsetDateTime> = row.try_get("waiting_since")?;
            let task = sqlx::query(concat!(
                "SELECT ",
                task_cols!(),
                " FROM tasks WHERE id = $1"
            ))
            .bind(id.as_uuid())
            .fetch_optional(&mut *conn)
            .await?
            .as_ref()
            .map(task_from)
            .transpose()?;
            let (Some(task), Some(pr)) = (task, pr_of(&mut conn, id).await?) else {
                continue;
            };
            let Some(delivery) = delivery_of(&mut conn, task.project_id).await? else {
                continue;
            };
            let Some(last) = delivery.last_stage() else {
                continue;
            };
            if task.delivery_stage.is_some_and(|s| s >= last) {
                continue;
            }
            out.push(InFlight {
                waiting_since: waiting.unwrap_or(task.updated_at),
                task,
                pr,
                delivery,
            });
        }
        out.sort_by_key(|f| (f.waiting_since, f.task.id));
        Ok(out)
    }

    async fn fallback_candidates(&self, repo: &str) -> StoreResult<Vec<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE status NOT IN ('done', 'cancelled')
               AND NOT EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id)
               AND EXISTS (SELECT 1 FROM project_delivery d
                            WHERE d.project_id = tasks.project_id AND d.stages <> '[]'::jsonb
                              AND d.github_enabled AND d.repo = $1)
             ORDER BY created_at, id"
        ))
        .bind(repo)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    async fn update_pr_snapshot(
        &self,
        s: &PrSnapshot,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TaskPr>> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): the row read here is the one a link or unlink
        // replaces under the same lock.
        task_lock(&mut tx).await?;
        let task: Option<Uuid> =
            sqlx::query_scalar("SELECT task_id FROM task_prs WHERE repo = $1 AND number = $2")
                .bind(&s.repo)
                .bind(s.number)
                .fetch_optional(&mut *tx)
                .await?;
        let previous = match task {
            Some(t) if task_locked(&mut tx, t.into()).await?.is_some() => {
                pr_of(&mut tx, t.into()).await?
            }
            _ => None,
        };
        let Some(previous) = previous.filter(|p| p.number == Some(s.number)) else {
            tx.rollback().await?;
            return Ok(None);
        };
        sqlx::query(
            "UPDATE task_prs
                SET ci_state = CASE WHEN head_sha IS DISTINCT FROM $2 THEN 'none' ELSE ci_state END,
                    ci_failing = CASE WHEN head_sha IS DISTINCT FROM $2 THEN '[]'::jsonb
                                      ELSE ci_failing END,
                    head_ref = $1, head_sha = $2, base_ref = $3, title = $4, state = $5,
                    merged_at = $6, merge_commit_sha = $7, mergeable = COALESCE($8, mergeable),
                    checked_at = $9
              WHERE task_id = $10",
        )
        .bind(&s.head_ref)
        .bind(&s.head_sha)
        .bind(&s.base_ref)
        .bind(cap_chars(&s.title, PR_TITLE_MAX))
        .bind(s.state.as_str())
        .bind(s.merged_at)
        .bind(&s.merge_commit_sha)
        .bind(&s.mergeable)
        .bind(now)
        .bind(previous.task_id.as_uuid())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(previous))
    }

    async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        let mut tx = begin(&self.pool).await?;
        task_lock(&mut tx).await?;
        let pr = match task_locked(&mut tx, w.task).await? {
            Some(_) => pr_of(&mut tx, w.task).await?,
            None => None,
        };
        let Some(pr) = pr.filter(|p| p.head_sha.as_deref() == Some(w.head_sha.as_str())) else {
            tx.rollback().await?;
            return Ok(None);
        };
        let previous = pr.ci_state;
        if previous == w.state && pr.ci_failing == w.failing {
            tx.rollback().await?;
            return Ok(Some(CiWritten {
                previous,
                changed: false,
                noted: false,
            }));
        }
        sqlx::query(
            "UPDATE task_prs SET ci_state = $1, ci_failing = $2::jsonb, checked_at = $3
              WHERE task_id = $4",
        )
        .bind(w.state.as_str())
        .bind(serde_json::to_string(&w.failing).expect("strings serialize"))
        .bind(w.now)
        .bind(w.task.as_uuid())
        .execute(&mut *tx)
        .await?;
        let changed = previous != w.state;
        let mut noted = false;
        if changed {
            if w.state == CiState::Failing
                && let Some(note) = &w.note
            {
                let sent: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM task_events
                      WHERE task_id = $1 AND kind = 'ci_changed'
                        AND payload->>'state' = 'failing' AND payload->>'head_sha' = $2",
                )
                .bind(w.task.as_uuid())
                .bind(&w.head_sha)
                .fetch_one(&mut *tx)
                .await?;
                if sent == 0 {
                    insert_message(&mut tx, note, None).await?;
                    noted = true;
                }
            }
            insert_event(&mut tx, &ci_changed_event(w), None).await?;
        }
        tx.commit().await?;
        Ok(Some(CiWritten {
            previous,
            changed,
            noted,
        }))
    }

    async fn record_review(&self, w: &ReviewWrite) -> StoreResult<bool> {
        let mut tx = begin(&self.pool).await?;
        task_lock(&mut tx).await?;
        if task_locked(&mut tx, w.task).await?.is_none() {
            tx.rollback().await?;
            return Ok(false);
        }
        let done = sqlx::query(
            "UPDATE task_prs
                SET review_state = $1,
                    review_comment_cursor = GREATEST(review_comment_cursor, $2),
                    review_cursor = GREATEST(review_cursor, $3)
              WHERE task_id = $4 AND number = $5
                AND (review_state <> $1 OR review_comment_cursor < $2 OR review_cursor < $3)",
        )
        .bind(w.review_state.as_str())
        .bind(w.comment_cursor)
        .bind(w.review_cursor)
        .bind(w.task.as_uuid())
        .bind(w.number)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some(note) = &w.note {
            insert_message(&mut tx, note, None).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn set_github_health(
        &self,
        scope: &str,
        state: HealthState,
        until: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.pool).await?;
        let current: Option<String> =
            sqlx::query_scalar("SELECT state FROM github_health WHERE scope = $1 FOR UPDATE")
                .bind(scope)
                .fetch_optional(&mut *tx)
                .await?;
        let ok = state == HealthState::Ok;
        let changed = match current.as_deref() {
            Some(c) => c != state.as_str(),
            None => !ok,
        };
        sqlx::query(
            "INSERT INTO github_health (scope, state, since, until, last_ok_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (scope) DO UPDATE
                SET since = CASE WHEN github_health.state = excluded.state
                                 THEN github_health.since ELSE excluded.since END,
                    state = excluded.state,
                    until = excluded.until,
                    last_ok_at = COALESCE(excluded.last_ok_at, github_health.last_ok_at)",
        )
        .bind(scope)
        .bind(state.as_str())
        .bind(now)
        .bind(until)
        .bind(ok.then_some(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(changed)
    }

    async fn github_health(&self) -> StoreResult<Vec<GithubHealth>> {
        sqlx::query(
            "SELECT scope, state, since, until, last_ok_at FROM github_health ORDER BY scope",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(GithubHealth {
                scope: row.try_get("scope")?,
                state: parse_text(row.try_get("state")?)?,
                since: row.try_get("since")?,
                until: row.try_get("until")?,
                last_ok_at: row.try_get("last_ok_at")?,
            })
        })
        .collect()
    }

    async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent> {
        let id = AgentId::new().as_uuid();
        let mut tx = begin(&self.pool).await?;
        // A home project retired by a merge resolves to the project it moved into.
        let project = match project {
            Some(p) => Some(live_project(&mut tx, p).await?.as_uuid()),
            None => None,
        };
        let inserted = sqlx::query(
            "INSERT INTO agents (id, project_id, host, harness, created_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT ON CONSTRAINT agents_identity DO NOTHING",
        )
        .bind(id)
        .bind(project)
        .bind(host)
        .bind(harness)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if inserted && project.is_some() {
            sqlx::query(
                "INSERT INTO agent_cursors (agent_id, project_id, acked_seq, updated_at)
                 VALUES ($1, $2, (SELECT COALESCE(MAX(seq), 0) FROM messages), $3)",
            )
            .bind(id)
            .bind(project)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        let row = sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE project_id IS NOT DISTINCT FROM $1 AND host = $2 AND harness = $3",
        )
        .bind(project)
        .bind(host)
        .bind(harness)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        agent_from(&row, "")
    }

    async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>> {
        // An agent folded away by a project merge resolves to the one it was folded into.
        sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)",
        )
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(|row| agent_from(row, ""))
        .transpose()
    }

    async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE merged_into IS NULL
             ORDER BY created_at DESC, id DESC LIMIT $1",
        )
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| agent_from(row, ""))
        .collect()
    }

    async fn create_session(
        &self,
        id: SessionId,
        agent: AgentId,
        token: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<Session> {
        // Under `MERGE_LOCK` shared, so a merge cannot commit between the resolution and
        // the insert (it would not see this row to move it).
        let mut tx = begin(&self.pool).await?;
        sqlx::query(
            // An agent folded away by a merge (between the caller's lookup and this
            // insert) never gets a new session: it goes to the agent it was folded into.
            "INSERT INTO sessions
                 (id, agent_id, token_id, started_at, last_heartbeat_at, last_tool_call_at)
             VALUES ($1, COALESCE((SELECT merged_into FROM agents WHERE id = $2), $2),
                     $3, $4, $4, $4)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.as_uuid())
        .bind(agent.as_uuid())
        .bind(token.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_session(id)
            .await?
            .ok_or(StoreError::NotFound("session"))
    }

    async fn touch_heartbeat(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        let done = sqlx::query("UPDATE sessions SET last_heartbeat_at = $1 WHERE id = $2")
            .bind(now)
            .bind(id.as_uuid())
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    async fn touch_tool_call(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        let done = sqlx::query(
            "UPDATE sessions SET last_tool_call_at = $1, last_heartbeat_at = $1 WHERE id = $2",
        )
        .bind(now)
        .bind(id.as_uuid())
        .execute(&self.pool)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        sqlx::query(concat!(
            "SELECT ",
            session_cols!(),
            " FROM sessions s WHERE s.id = $1"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(session_from)
        .transpose()
    }

    async fn list_sessions(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        let sql = concat!(
            "SELECT ",
            session_cols!(),
            ", a.id AS a_id, a.project_id AS a_project_id, a.host AS a_host,
                    a.harness AS a_harness, a.created_at AS a_created_at
             FROM sessions s JOIN agents a ON a.id = s.agent_id
             WHERE ($1::uuid IS NULL OR a.project_id = $1) AND a.merged_into IS NULL
             ORDER BY s.started_at, s.id"
        );
        sqlx::query(sql)
            .bind(project.map(|p| p.as_uuid()))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    async fn insert_task(
        &self,
        task: &Task,
        extra_projects: &[ProjectId],
        cover: Option<SessionId>,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
    ) -> StoreResult<TaskInsert> {
        let mut tx = begin(&self.pool).await?;
        // Project, creator and chain ids resolve through merges here, under `MERGE_LOCK`.
        let live = live_task(&mut tx, task).await?;
        let task = &live;
        let mut extras = Vec::with_capacity(extra_projects.len());
        for p in extra_projects {
            extras.push(live_project(&mut tx, *p).await?);
        }
        let extra_projects = extras.as_slice();
        let mut sanctioned = task.sanctioned;
        if let Some(parent) = task.parent_id {
            // The lock order (see `TASK_LOCK`): `insert_parent_above` moves the parent and its
            // participating projects under the same lock, so the placement and the project
            // check below see it either before or after, whole. Then the parent's row:
            // FOR SHARE holds off a concurrent claim moving the parent into `planning`, and a
            // release, force-release or cancel that would end the covering rule.
            task_lock(&mut tx).await?;
            let row: Option<(String, bool)> = sqlx::query_as(
                "SELECT status,
                        COALESCE(sanctioned AND (NOT requires_plan OR plan_state = 'approved')
                                   AND owner_session_id = $2
                                   AND status IN ('planning', 'claimed', 'blocked', 'review'),
                                 false)
                   FROM tasks WHERE id = $1 FOR SHARE",
            )
            .bind(parent.as_uuid())
            .bind(cover.map(|s| s.as_uuid()))
            .fetch_optional(&mut *tx)
            .await?;
            if row.as_ref().is_some_and(|(status, _)| status == "planning") {
                tx.commit().await?;
                return Ok(TaskInsert::ParentPlanning);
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
        let task = Task {
            sanctioned,
            ..task.clone()
        };
        write_task_rows(&mut tx, &task, extra_projects, token, event, first_message).await?;
        tx.commit().await?;
        Ok(TaskInsert::Inserted { sanctioned })
    }

    async fn insert_parent_above(
        &self,
        req: &InsertParentRequest<'_>,
    ) -> StoreResult<Option<ParentInserted>> {
        let id = req.task.as_uuid();
        let mut tx = begin(&self.pool).await?;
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
        // The new parent is held by the running task's holder, as read here; project, creator
        // and chain ids resolve through merges, under `MERGE_LOCK`.
        let (parent, child, claimed) = parent_above_rows(req, &running);
        let parent = live_task(&mut tx, &parent).await?;
        let child = live_task(&mut tx, &child).await?;
        insert_task_row(&mut tx, &parent, req.token).await?;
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
        insert_event(&mut tx, req.parent_event, req.token).await?;
        insert_message(&mut tx, req.parent_first, req.token).await?;
        insert_event(&mut tx, &claimed, req.token).await?;
        insert_event(&mut tx, req.moved_event, req.token).await?;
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

    async fn add_task_projects(
        &self,
        req: &AddProjectsRequest<'_>,
    ) -> StoreResult<Option<ProjectsAdded>> {
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.as_uuid()), Some(s.as_uuid())),
            None => (None, None),
        };
        let mut tx = begin(&self.pool).await?;
        // The guard, as a locking read (a no-op addition writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = $1 AND parent_id IS NULL AND status NOT IN ('done', 'cancelled')
               AND ($2::uuid IS NULL OR created_by_agent_id = $2
                    OR (owner_session_id = $3::uuid
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))
             FOR UPDATE"
        ))
        .bind(req.task.as_uuid())
        .bind(agent)
        .bind(session)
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

    async fn relate_tasks(&self, req: &RelateRequest<'_>) -> StoreResult<Related> {
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.as_uuid()), Some(s.as_uuid())),
            None => (None, None),
        };
        let id = req.task.as_uuid();
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): link writes count and lock other tasks' rows
        // (a duplicate's cancellation may lock its parent), so they take it first and run one
        // at a time.
        task_lock(&mut tx).await?;
        // The guard, as a locking read (a no-op change writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = $1
               AND ($2::uuid IS NULL OR created_by_agent_id = $2
                    OR (owner_session_id = $3::uuid
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))
             FOR UPDATE"
        ))
        .bind(id)
        .bind(agent)
        .bind(session)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        let Some(mut task) = guarded else {
            tx.commit().await?;
            return Ok(Related::Denied);
        };
        if req.cancel.is_some() && task.status == TaskStatus::Done {
            return Ok(Related::DuplicateOfDone);
        }
        const UNLINK: &str = "DELETE FROM task_links
             WHERE (task_id = $1 AND target_id = $2) OR (task_id = $2 AND target_id = $1)";
        let mut removed = Vec::new();
        for other in req.remove {
            let gone = sqlx::query(UNLINK)
                .bind(id)
                .bind(other.as_uuid())
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if gone > 0 {
                removed.push(*other);
            }
        }
        let mut added = Vec::new();
        for (target, kind) in req.add {
            let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM tasks WHERE id = $1")
                .bind(target.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
            if exists.is_none() {
                return Ok(Related::UnknownTarget(*target));
            }
            let same: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM task_links WHERE task_id = $1 AND target_id = $2 AND kind = $3",
            )
            .bind(id)
            .bind(target.as_uuid())
            .bind(kind.as_str())
            .fetch_optional(&mut *tx)
            .await?;
            if same.is_some() {
                continue;
            }
            sqlx::query(UNLINK)
                .bind(id)
                .bind(target.as_uuid())
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO task_links (task_id, target_id, kind, created_at)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(id)
            .bind(target.as_uuid())
            .bind(kind.as_str())
            .bind(req.event.at)
            .execute(&mut *tx)
            .await?;
            added.push(TaskLink {
                task_id: req.task,
                target_id: *target,
                kind: *kind,
                created_at: req.event.at,
            });
        }
        if added.is_empty() && removed.is_empty() && req.cancel.is_none() {
            tx.commit().await?;
            return Ok(Related::Applied {
                task,
                added,
                removed,
                cancelled: None,
            });
        }
        let touched = std::iter::once(req.task).chain(added.iter().map(|l| l.target_id));
        for t in touched {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM task_links WHERE task_id = $1 OR target_id = $1",
            )
            .bind(t.as_uuid())
            .fetch_one(&mut *tx)
            .await?;
            if n > i64::from(req.max_links) {
                return Ok(Related::TooMany(t));
            }
        }
        // A re-added duplicate link changes no link, only the cancellation below.
        if !added.is_empty() || !removed.is_empty() {
            task = sqlx::query(concat!(
                "UPDATE tasks SET version = version + 1, updated_at = $1 WHERE id = $2 RETURNING ",
                task_cols!()
            ))
            .bind(req.event.at)
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .map_err(StoreError::from)
            .and_then(|row| task_from(&row))?;
            let mut event = req.event.clone();
            event.payload = Some(related_payload(&added, &removed));
            insert_event(&mut tx, &event, req.token).await?;
        }
        let cancelled = match &req.cancel {
            Some(cancel) if task.status != TaskStatus::Cancelled => {
                let done = transition_in(&mut tx, cancel, None).await?.ok_or_else(|| {
                    StoreError::Corrupt(format!("task {} did not cancel under its lock", req.task))
                })?;
                task = done.task.clone();
                Some(done)
            }
            _ => None,
        };
        tx.commit().await?;
        Ok(Related::Applied {
            task,
            added,
            removed,
            cancelled,
        })
    }

    async fn move_task(&self, req: &MoveRequest) -> StoreResult<Moved> {
        let (agent, session) = match req.editor {
            Some((a, s)) => (Some(a.as_uuid()), Some(s.as_uuid())),
            None => (None, None),
        };
        let id = req.task.as_uuid();
        let parent = req.parent.as_uuid();
        let mut tx = begin(&self.pool).await?;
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
        tx.commit().await?;
        Ok(Moved::Moved(task))
    }

    async fn task_links(&self, task: TaskId) -> StoreResult<Vec<TaskLink>> {
        sqlx::query(
            "SELECT task_id, target_id, kind, created_at FROM task_links
             WHERE task_id = $1 OR target_id = $1 ORDER BY created_at, task_id, target_id",
        )
        .bind(task.as_uuid())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(TaskLink {
                task_id: row.try_get::<Uuid, _>("task_id")?.into(),
                target_id: row.try_get::<Uuid, _>("target_id")?.into(),
                kind: parse_text(row.try_get("kind")?)?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
    }

    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks WHERE id = $1"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()
    }

    async fn list_settings(&self, scope: SettingScope) -> StoreResult<Vec<StoredSetting>> {
        let mut c = self.pool.acquire().await?;
        let Some(scope) = setting_scope(&mut c, scope).await? else {
            return Ok(vec![]);
        };
        let rows = sqlx::query(
            "SELECT key, value::text AS value, updated_at, updated_by FROM settings
              WHERE scope = $1 ORDER BY key",
        )
        .bind(scope)
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(StoredSetting {
                    key: r.try_get("key")?,
                    value: json_of(r.try_get("value")?)?,
                    updated_at: r.try_get("updated_at")?,
                    updated_by: r.try_get("updated_by")?,
                })
            })
            .collect()
    }

    async fn put_setting(
        &self,
        scope: SettingScope,
        key: &str,
        value: Option<&serde_json::Value>,
        by: &str,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        // `MERGE_LOCK` shared (in `begin`), then the settings lock: the project resolves
        // to its survivor and no fold can land before this commits.
        let mut tx = begin(&self.pool).await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SETTINGS_LOCK)
            .execute(&mut *tx)
            .await?;
        let scope = setting_scope(&mut tx, scope)
            .await?
            .ok_or(StoreError::NotFound("project"))?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT value::text FROM settings WHERE scope = $1 AND key = $2")
                .bind(&scope)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
        let before = previous.as_deref().map(json_of).transpose()?;
        if before.as_ref() == value {
            return Ok(false);
        }
        let text = value.map(serde_json::Value::to_string);
        match &text {
            Some(v) => {
                sqlx::query(
                    "INSERT INTO settings (scope, key, value, updated_at, updated_by)
                     VALUES ($1, $2, $3::jsonb, $4, $5)
                     ON CONFLICT (scope, key) DO UPDATE SET
                         value = excluded.value,
                         updated_at = excluded.updated_at,
                         updated_by = excluded.updated_by",
                )
                .bind(&scope)
                .bind(key)
                .bind(v)
                .bind(now)
                .bind(by)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM settings WHERE scope = $1 AND key = $2")
                    .bind(&scope)
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query(
            "INSERT INTO setting_events (scope, key, value, previous, at, actor)
             VALUES ($1, $2, $3::jsonb, $4::jsonb, $5, $6)",
        )
        .bind(&scope)
        .bind(key)
        .bind(&text)
        .bind(&previous)
        .bind(now)
        .bind(by)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn setting_events(
        &self,
        scope: SettingScope,
        limit: u32,
    ) -> StoreResult<Vec<SettingEvent>> {
        let mut c = self.pool.acquire().await?;
        let Some(scope) = setting_scope(&mut c, scope).await? else {
            return Ok(vec![]);
        };
        let rows = sqlx::query(
            "SELECT seq, scope, key, value::text AS value, previous::text AS previous, at, actor
               FROM setting_events
              WHERE scope = $1 ORDER BY seq DESC LIMIT $2",
        )
        .bind(scope)
        .bind(i64::from(limit))
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                let opt = |col: &str| -> StoreResult<Option<serde_json::Value>> {
                    r.try_get::<Option<&str>, _>(col)?.map(json_of).transpose()
                };
                Ok(SettingEvent {
                    seq: r.try_get("seq")?,
                    scope: SettingScope::from_db(r.try_get("scope")?)
                        .map_err(StoreError::Corrupt)?,
                    key: r.try_get("key")?,
                    value: opt("value")?,
                    previous: opt("previous")?,
                    at: r.try_get("at")?,
                    by: r.try_get("actor")?,
                })
            })
            .collect()
    }

    async fn wake_settings(&self, project: ProjectId) -> StoreResult<ProjectWakeSettings> {
        let row = sqlx::query(
            "SELECT auto_start, headless_enabled, headless_harness, max_concurrent_runs,
                    daily_run_cap, max_run_minutes, max_budget_usd
               FROM project_wake_settings
              WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)",
        )
        .bind(project.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(ProjectWakeSettings::defaults(project));
        };
        Ok(ProjectWakeSettings {
            project_id: project,
            auto_start: row.try_get("auto_start")?,
            headless_enabled: row.try_get("headless_enabled")?,
            headless_harness: row.try_get("headless_harness")?,
            max_concurrent_runs: to_u32(row.try_get("max_concurrent_runs")?)?,
            daily_run_cap: to_u32(row.try_get("daily_run_cap")?)?,
            max_run_minutes: to_u32(row.try_get("max_run_minutes")?)?,
            max_budget_usd: row.try_get("max_budget_usd")?,
        })
    }

    async fn put_wake_settings(
        &self,
        s: &ProjectWakeSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        // The project id resolves through merges in the statement, under `MERGE_LOCK`.
        let mut tx = begin(&self.pool).await?;
        sqlx::query(
            "INSERT INTO project_wake_settings
                 (project_id, auto_start, headless_enabled, headless_harness,
                  max_concurrent_runs, daily_run_cap, max_run_minutes, max_budget_usd,
                  updated_at)
             VALUES (COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1),
                     $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (project_id) DO UPDATE SET
                 auto_start = excluded.auto_start,
                 headless_enabled = excluded.headless_enabled,
                 headless_harness = excluded.headless_harness,
                 max_concurrent_runs = excluded.max_concurrent_runs,
                 daily_run_cap = excluded.daily_run_cap,
                 max_run_minutes = excluded.max_run_minutes,
                 max_budget_usd = excluded.max_budget_usd,
                 updated_at = excluded.updated_at",
        )
        .bind(s.project_id.as_uuid())
        .bind(s.auto_start)
        .bind(s.headless_enabled)
        .bind(&s.headless_harness)
        .bind(i64::from(s.max_concurrent_runs))
        .bind(i64::from(s.daily_run_cap))
        .bind(i64::from(s.max_run_minutes))
        .bind(s.max_budget_usd)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn server_settings(&self) -> StoreResult<ServerSettings> {
        let row =
            sqlx::query("SELECT wake_paused, headless_paused FROM server_settings WHERE id = 1")
                .fetch_optional(&self.pool)
                .await?;
        let Some(row) = row else {
            return Ok(ServerSettings::default());
        };
        Ok(ServerSettings {
            wake_paused: row.try_get("wake_paused")?,
            headless_paused: row.try_get("headless_paused")?,
        })
    }

    async fn put_server_settings(
        &self,
        s: &ServerSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO server_settings (id, wake_paused, headless_paused, updated_at)
             VALUES (1, $1, $2, $3)
             ON CONFLICT (id) DO UPDATE SET
                 wake_paused = excluded.wake_paused,
                 headless_paused = excluded.headless_paused,
                 updated_at = excluded.updated_at",
        )
        .bind(s.wake_paused)
        .bind(s.headless_paused)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        // The sender resolves through merges in the statement, under `MERGE_LOCK`.
        let mut tx = begin(&self.pool).await?;
        sqlx::query(
            "INSERT INTO wake_attempts
                 (id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                  outcome, detail, pr_url, created_at)
             VALUES ($1, $2, $3, $4, $5,
                     COALESCE((SELECT merged_into FROM agents WHERE id = $6), $6),
                     $7, $8, $9, $10, $11, $12)",
        )
        .bind(a.id)
        .bind(a.kind.as_str())
        .bind(a.trigger.as_str())
        .bind(a.task_id.map(|t| t.as_uuid()))
        .bind(a.session_id.map(|s| s.as_uuid()))
        .bind(a.from_agent_id.map(|g| g.as_uuid()))
        .bind(a.runner_id)
        .bind(a.run_id)
        .bind(a.outcome.as_str())
        .bind(&a.detail)
        .bind(&a.pr_url)
        .bind(a.at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>> {
        sqlx::query(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE session_id = $1 AND kind = 'wake' AND outcome = 'sent'
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(session.as_uuid())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(attempt_from)
        .transpose()
    }

    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        let triggers: Option<Vec<&str>> = q
            .triggers
            .as_ref()
            .map(|list| list.iter().map(|t| t.as_str()).collect());
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wake_attempts
              WHERE kind = $1 AND outcome = $2 AND created_at >= $3
                AND ($4::uuid IS NULL OR session_id = $4)
                AND ($5::uuid IS NULL OR task_id = $5)
                AND ($6::uuid IS NULL
                     OR COALESCE((SELECT merged_into FROM agents WHERE id = from_agent_id),
                                 from_agent_id)
                        = COALESCE((SELECT merged_into FROM agents WHERE id = $6), $6))
                AND ($7::text[] IS NULL OR trigger = ANY($7::text[]))",
        )
        .bind(q.kind.as_str())
        .bind(q.outcome.as_str())
        .bind(q.since)
        .bind(q.session.map(|s| s.as_uuid()))
        .bind(q.task.map(|t| t.as_uuid()))
        .bind(q.from_agent.map(|a| a.as_uuid()))
        .bind(&triggers)
        .fetch_one(&self.pool)
        .await?;
        to_u32(n)
    }

    async fn find_request(
        &self,
        from: AgentId,
        project: ProjectId,
        dedupe_key: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Option<Task>> {
        find_request_in(&self.pool, from, project, dedupe_key, since).await
    }

    async fn count_requests_by(&self, from: AgentId, since: OffsetDateTime) -> StoreResult<u32> {
        count_requests_in(&self.pool, from, since).await
    }

    async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        oldest_request_in(&self.pool, from, since).await
    }

    async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32> {
        count_pending_in(&self.pool, project).await
    }

    async fn insert_request(
        &self,
        task: &Task,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        admit: &RequestAdmission,
    ) -> StoreResult<RequestInsert> {
        let key = task
            .request_dedupe_key
            .as_deref()
            .ok_or_else(|| StoreError::Corrupt(format!("request {} has no dedupe key", task.id)))?;
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): it also serialises concurrent requests, so
        // the dedupe lookup, the caps and the insert see one another.
        task_lock(&mut tx).await?;
        // Project, sender and chain ids resolve through merges here, under `MERGE_LOCK`, so
        // the caps count the surviving agent's and project's requests.
        let live = live_task(&mut tx, task).await?;
        let task = &live;
        let from = task.created_by.ids().0.ok_or_else(|| {
            StoreError::Corrupt(format!("request {} has no creating agent", task.id))
        })?;
        if let Some(existing) =
            find_request_in(&mut *tx, from, task.project_id, key, admit.dedupe_since).await?
        {
            tx.commit().await?;
            return Ok(RequestInsert::Existing(Box::new(existing)));
        }
        if count_requests_in(&mut *tx, from, admit.rate_since).await? >= admit.per_hour {
            let oldest = oldest_request_in(&mut *tx, from, admit.rate_since)
                .await?
                .unwrap_or(task.created_at);
            tx.commit().await?;
            return Ok(RequestInsert::TooMany { oldest });
        }
        if count_pending_in(&mut *tx, task.project_id).await? >= admit.pending_cap {
            tx.commit().await?;
            return Ok(RequestInsert::ProjectFull);
        }
        if let Some(parent) = task.parent_id {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1 FOR SHARE")
                    .bind(parent.as_uuid())
                    .fetch_optional(&mut *tx)
                    .await?;
            if status.as_deref() == Some("planning") {
                tx.commit().await?;
                return Ok(RequestInsert::ParentPlanning);
            }
        }
        write_task_rows(&mut tx, task, &[], token, event, first_message).await?;
        tx.commit().await?;
        Ok(RequestInsert::Inserted)
    }

    async fn task_projects(&self, id: TaskId) -> StoreResult<Vec<ProjectId>> {
        Ok(sqlx::query_scalar::<_, Uuid>(
            "SELECT project_id FROM task_projects WHERE task_id = $1 ORDER BY project_id",
        )
        .bind(id.as_uuid())
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(Into::into)
        .collect())
    }

    async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<SessionId>> {
        let mut tx = begin(&self.pool).await?;
        let row =
            sqlx::query("SELECT wake_task_id, wake_until FROM sessions WHERE id = $1 FOR UPDATE")
                .bind(session.as_uuid())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(StoreError::NotFound("session"))?;
        let task: Option<Uuid> = row.try_get("wake_task_id")?;
        let until: Option<OffsetDateTime> = row.try_get("wake_until")?;
        if let Some(channel) = channel {
            sqlx::query("UPDATE sessions SET wake_channel = $1 WHERE id = $2")
                .bind(channel.as_str())
                .bind(session.as_uuid())
                .execute(&mut *tx)
                .await?;
        }
        let mut cleared = false;
        if let Some(state) = state {
            let busy = state == TurnState::Busy && until.is_some() && task.is_none();
            // The guard is the rule: a report older than the stored one changes nothing.
            let applied = sqlx::query(
                "UPDATE sessions
                    SET turn_state_at = CASE WHEN $1 <> turn_state THEN $2 ELSE turn_state_at END,
                        turn_state = $1,
                        turn_reported_at = COALESCE($3, turn_reported_at),
                        wake_until = CASE WHEN $4 THEN NULL ELSE wake_until END
                  WHERE id = $5
                    AND ($3::timestamptz IS NULL OR turn_reported_at IS NULL
                         OR turn_reported_at <= $3)",
            )
            .bind(state.as_str())
            .bind(now)
            .bind(reported_at)
            .bind(busy)
            .bind(session.as_uuid())
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            cleared = busy && applied;
        }
        tx.commit().await?;
        Ok(cleared.then_some(session))
    }

    async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        // The guarded UPDATE is the lock: a concurrent reserver waits on the row lock, then
        // re-checks the guard against the committed row and finds it reserved. A new job's
        // task must also still be routable by `list_queued`'s rule (sanctioned; open, or a
        // lapsed claim; no other live reservation): under `TASK_LOCK`, its row is locked and
        // re-read first, so a claim or cancel either commits before (and the task is not
        // routable) or waits until this reservation commits (and then clears it).
        let mut tx = begin(&self.pool).await?;
        if let (Some(task), true) = (r.task, r.new_job) {
            task_lock(&mut tx).await?;
            let routable = sqlx::query_scalar::<_, i32>(
                "SELECT 1 FROM tasks t
                  WHERE t.id = $1
                    AND t.sanctioned
                    AND (t.status = 'open'
                         OR (t.status IN ('claimed', 'planning') AND t.lease_expires_at <= $2))
                    AND NOT EXISTS (SELECT 1 FROM sessions o
                                     WHERE o.wake_task_id = t.id AND o.wake_until > $2
                                       AND o.id <> $3)
                  FOR UPDATE OF t",
            )
            .bind(task.as_uuid())
            .bind(r.now)
            .bind(r.session.as_uuid())
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
            if !routable {
                return Ok(false);
            }
        }
        let done = sqlx::query(
            "UPDATE sessions
                SET wake_task_id = $1, wake_until = $2, last_woken_at = $3
              WHERE id = $4
                AND wake_channel <> 'none'
                AND turn_state = 'idle' AND turn_state_at <= $5
                AND last_heartbeat_at >= $6
                AND (wake_until IS NULL OR wake_until <= $3)
                AND (NOT $7 OR NOT EXISTS (
                        SELECT 1 FROM tasks t
                         WHERE t.owner_session_id = sessions.id
                           AND t.status IN ('planning', 'claimed', 'blocked', 'review')))",
        )
        .bind(r.task.map(|t| t.as_uuid()))
        .bind(r.until)
        .bind(r.now)
        .bind(r.session.as_uuid())
        .bind(r.idle_before)
        .bind(r.live_since)
        .bind(r.new_job)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.pool).await?;
        let done = sqlx::query(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE id = $1 AND wake_until IS NOT NULL
                AND (wake_task_id IS NULL OR wake_task_id = $2)",
        )
        .bind(session.as_uuid())
        .bind(task.map(|t| t.as_uuid()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>> {
        let mut tx = begin(&self.pool).await?;
        let mut ids: Vec<SessionId> = sqlx::query_scalar::<_, Uuid>(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE wake_task_id = $1 RETURNING id",
        )
        .bind(task.as_uuid())
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(Into::into)
        .collect();
        tx.commit().await?;
        ids.sort_by_key(|s| s.as_uuid());
        Ok(ids)
    }

    async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        let mut tx = begin(&self.pool).await?;
        let expired: Vec<(SessionId, Option<TaskId>)> = sqlx::query(
            "SELECT id, wake_task_id FROM sessions WHERE wake_until <= $1
              ORDER BY id FOR UPDATE",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<Uuid, _>("id")?.into(),
                row.try_get::<Option<Uuid>, _>("wake_task_id")?
                    .map(Into::into),
            ))
        })
        .collect::<StoreResult<_>>()?;
        let ids: Vec<Uuid> = expired.iter().map(|(s, _)| s.as_uuid()).collect();
        sqlx::query(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL WHERE id = ANY($1)",
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(expired)
    }

    async fn wake_candidates(
        &self,
        live_since: OffsetDateTime,
        idle_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        let sql = concat!(
            "SELECT ",
            session_cols!(),
            ", a.id AS a_id, a.project_id AS a_project_id, a.host AS a_host,
                    a.harness AS a_harness, a.created_at AS a_created_at
             FROM sessions s JOIN agents a ON a.id = s.agent_id
             WHERE s.last_heartbeat_at >= $1
               AND s.turn_state = 'idle' AND s.turn_state_at <= $2
               AND s.wake_channel <> 'none'
               AND (s.wake_until IS NULL OR s.wake_until <= $3)
             ORDER BY s.last_woken_at NULLS FIRST, s.turn_state_at, s.id"
        );
        sqlx::query(sql)
            .bind(live_since)
            .bind(idle_before)
            .bind(now)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
               WHERE sanctioned
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= $1))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.wake_task_id = tasks.id AND s.wake_until > $1)
               ORDER BY COALESCE((SELECT MAX(e.created_at) FROM task_events e
                                   WHERE e.task_id = tasks.id AND e.kind = 'queued'),
                                 tasks.lease_expires_at, tasks.created_at),
                        tasks.id"
        ))
        .bind(now)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        let (mode, since) = filter.done.parts();
        // A literal `status = 'done'` lets the planner use the partial index `tasks_done`;
        // `DoneNewest` is only meaningful for done rows, so it always carries it.
        macro_rules! list_sql {
            ($done_only:literal, $tail:expr) => {
                concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks WHERE ",
                    $done_only,
                    task_where!(),
                    $tail
                )
            };
        }
        let done_only = filter.status == Some(TaskStatus::Done);
        let sql = match (filter.order, done_only) {
            (TaskOrder::Created, false) => list_sql!(
                "",
                " AND ($9::uuid IS NULL
                    OR (created_at, id) > (SELECT created_at, id FROM tasks WHERE id = $9))
                 ORDER BY created_at, id
                 LIMIT $10"
            ),
            (TaskOrder::Created, true) => list_sql!(
                "status = 'done' AND ",
                " AND ($9::uuid IS NULL
                    OR (created_at, id) > (SELECT created_at, id FROM tasks WHERE id = $9))
                 ORDER BY created_at, id
                 LIMIT $10"
            ),
            (TaskOrder::DoneNewest, _) => list_sql!(
                "status = 'done' AND ",
                " AND ($9::uuid IS NULL
                    OR (done_at, id) < (SELECT done_at, id FROM tasks WHERE id = $9))
                 ORDER BY done_at DESC, id DESC
                 LIMIT $10"
            ),
        };
        sqlx::query(sql)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(filter.status.map(|s| s.as_str()))
            .bind(filter.owner.map(|a| a.as_uuid()))
            .bind(filter.parent.map(|p| p.as_uuid()))
            .bind(filter.top_level)
            .bind(mode)
            .bind(since)
            .bind(filter.title.as_deref().map(like_pattern))
            .bind(filter.after.map(|t| t.as_uuid()))
            .bind(filter.limit.map(i64::from))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(task_from)
            .collect()
    }

    async fn ack_done_tasks(
        &self,
        ids: &[TaskId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let listed: Vec<uuid::Uuid> = ids.iter().map(|i| i.as_uuid()).collect();
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): one statement, many rows.
        task_lock(&mut tx).await?;
        let rows: Vec<uuid::Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE sub(id) AS (
                 SELECT id FROM tasks WHERE id = ANY($1) AND status = 'done'
                 UNION
                 SELECT t.id FROM tasks t JOIN sub ON t.parent_id = sub.id)
             UPDATE tasks SET acked_at = $2
              WHERE id IN (SELECT id FROM sub) AND status = 'done' AND acked_at IS NULL
              RETURNING id",
        )
        .bind(listed)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(TaskId::from).collect())
    }

    async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        let (mode, since) = filter.done.parts();
        let sql = if filter.status == Some(TaskStatus::Done) {
            concat!(
                "SELECT COUNT(*) FROM tasks WHERE status = 'done' AND ",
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
            .bind(since)
            .bind(filter.title.as_deref().map(like_pattern))
            .fetch_one(&self.pool)
            .await?;
        Ok(n as u64)
    }

    async fn append_task_event(&self, event: &TaskEvent) -> StoreResult<()> {
        let mut conn = self.pool.acquire().await?;
        insert_event(&mut conn, event, None).await
    }

    async fn task_events(&self, id: TaskId) -> StoreResult<Vec<TaskEvent>> {
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note,
                    payload::text AS payload, created_at
             FROM task_events WHERE task_id = $1 ORDER BY created_at, id",
        )
        .bind(id.as_uuid())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    async fn task_events_page(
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
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    async fn claim_task(&self, task: TaskId, req: &ClaimRequest) -> StoreResult<ClaimAttempt> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): a subtask's claim locks its parent too.
        if is_subtask(&mut tx, task).await? {
            task_lock(&mut tx).await?;
        }
        let req = &live_claim(&mut tx, req).await?;
        let attempt = claim_locked(&mut tx, task, req).await?;
        tx.commit().await?;
        Ok(attempt)
    }

    async fn claim_next_task(
        &self,
        project: ProjectId,
        req: &ClaimRequest,
    ) -> StoreResult<Option<Task>> {
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): the row picked may be a subtask.
        task_lock(&mut tx).await?;
        let req = &live_claim(&mut tx, req).await?;
        let project = live_project(&mut tx, project).await?;
        let c = &req.claimant;
        // Same reclaimable set as the claim guard minus same-agent takeover: open work and
        // abandoned (expired) claims. Rows another claimer has locked are skipped, and
        // `claim_locked` then applies the full guard to the row we locked.
        let picked: Option<Uuid> = sqlx::query_scalar(concat!(
            "SELECT id FROM tasks
              WHERE project_id = $1
                AND (status = 'open'
                     OR (status IN ('claimed', 'planning') AND lease_expires_at < $5))
                AND ",
            eligible!(),
            " ORDER BY created_at, id
              LIMIT 1
              FOR UPDATE SKIP LOCKED"
        ))
        .bind(project.as_uuid())
        .bind(&c.harness)
        .bind(&c.host)
        .bind(c.project.map(|p| p.as_uuid()))
        .bind(req.now)
        .fetch_optional(&mut *tx)
        .await?;
        let claimed = match picked {
            Some(id) => claim_locked(&mut tx, id.into(), req).await?.claimed,
            None => None,
        };
        tx.commit().await?;
        Ok(claimed)
    }

    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>> {
        let mut tx = begin(&self.pool).await?;
        let done = transition_in(&mut tx, req, None).await?;
        tx.commit().await?;
        Ok(done)
    }

    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        let mut tx = begin(&self.pool).await?;
        let previous: Option<(String, String)> =
            sqlx::query_as("SELECT title, body FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(req.task.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((title, body)) = previous else {
            return Ok(None);
        };
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET title = COALESCE($1::text, title), body = COALESCE($2::text, body),
                    version = version + 1, updated_at = $3
              WHERE id = $4
                AND status NOT IN ('done', 'cancelled')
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
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()?;
        if updated.is_some() {
            let mut event = req.event.clone();
            event.payload = Some(edit_payload(req, title, body));
            insert_event(&mut tx, &event, req.token).await?;
        }
        tx.commit().await?;
        Ok(updated)
    }

    async fn session_held_task(&self, task: TaskId, session: SessionId) -> StoreResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM task_events
                            WHERE task_id = $1 AND actor_session_id = $2
                              AND kind IN ('claimed', 'lease_expired_takeover'))",
        )
        .bind(task.as_uuid())
        .bind(session.as_uuid())
        .fetch_one(&self.pool)
        .await?)
    }

    async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: Duration,
    ) -> StoreResult<u64> {
        let mut tx = begin(&self.pool).await?;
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

    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        // MERGE_LOCK shared first (`begin`), so a merge cannot fold the caller's agent between
        // its resolution here and the commit.
        let mut tx = begin(&self.pool).await?;
        let rows = match w.explicit {
            // One task row: no `TASK_LOCK` needed.
            Some((task, agent)) => {
                let agent = live_agent(&mut tx, agent).await?;
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE id = $1 AND status NOT IN ('done', 'cancelled')
                       AND (created_by_agent_id = $2
                            OR (owner_session_id = $3
                                AND status IN ('planning', 'claimed', 'blocked', 'review')))
                     FOR UPDATE"
                ))
                .bind(task.as_uuid())
                .bind(agent.as_uuid())
                .bind(w.session.as_uuid())
                .fetch_all(&mut *tx)
                .await?
            }
            // Every task the session holds: several rows, so `TASK_LOCK` before any row lock.
            None => {
                task_lock(&mut tx).await?;
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE owner_session_id = $1
                       AND status IN ('planning', 'claimed', 'blocked', 'review')
                     ORDER BY id FOR UPDATE"
                ))
                .bind(w.session.as_uuid())
                .fetch_all(&mut *tx)
                .await?
            }
        };
        let tasks: Vec<Task> = rows.iter().map(task_from).collect::<StoreResult<_>>()?;
        let mut changed = Vec::new();
        for task in tasks {
            let stored = stored_workspace(&mut tx, task.id).await?;
            let Some(next) = workspace_change(stored.as_ref(), w, task.owner_session_id) else {
                continue;
            };
            sqlx::query(
                "INSERT INTO task_workspaces
                     (task_id, host, path, branch, explicit, pin_session, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (task_id) DO UPDATE
                    SET host = excluded.host, path = excluded.path, branch = excluded.branch,
                        explicit = excluded.explicit, pin_session = excluded.pin_session,
                        updated_at = excluded.updated_at",
            )
            .bind(task.id.as_uuid())
            .bind(&next.host)
            .bind(&next.path)
            .bind(&next.branch)
            .bind(next.explicit)
            .bind(next.pin_session.map(|s| s.as_uuid()))
            .bind(w.now)
            .execute(&mut *tx)
            .await?;
            let event = TaskEvent {
                id: Uuid::now_v7(),
                task_id: task.id,
                at: w.now,
                actor: w.actor,
                kind: TaskEventKind::Workspace,
                note: None,
                payload: Some(workspace_payload(
                    &next,
                    stored.as_ref(),
                    w.explicit.is_some(),
                )),
            };
            insert_event(&mut tx, &event, w.token).await?;
            changed.push(live_task(&mut tx, &task).await?);
        }
        tx.commit().await?;
        Ok(changed)
    }

    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        let row = sqlx::query(
            "SELECT host, path, branch, explicit, updated_at FROM task_workspaces
              WHERE task_id = $1",
        )
        .bind(task.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| {
            Ok(Workspace {
                host: r.try_get("host")?,
                path: r.try_get("path")?,
                branch: r.try_get("branch")?,
                explicit: r.try_get("explicit")?,
                updated_at: r.try_get("updated_at")?,
            })
        })
        .transpose()
    }

    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        let mut tx = begin(&self.pool).await?;
        let stored = insert_message(&mut tx, message, token).await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        let mut tx = begin(&self.pool).await?;
        let stored = insert_message(&mut tx, message, None).await?;
        if let Some(original) = message.reply_to {
            sqlx::query(
                "UPDATE message_recipients
                    SET acked_at = $1, delivered_at = COALESCE(delivered_at, $1),
                        read_at = COALESCE(read_at, $1)
                  WHERE message_id = $2 AND recipient_agent_id IS NULL
                    AND recipient_session_id IS NULL AND acked_at IS NULL",
            )
            .bind(now)
            .bind(original.as_uuid())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(stored)
    }

    async fn get_message(&self, id: MessageId) -> StoreResult<Option<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m WHERE m.id = $1"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(message_from)
        .transpose()
    }

    async fn inbox(
        &self,
        to: Recipient,
        filter: &InboxFilter,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<InboxItem>> {
        let (agent, session) = recipient_binds(to);
        let mut tx = begin(&self.pool).await?;
        materialize(&mut tx, to).await?;
        // Stamp first delivery and read the rows back in one statement: the CTE picks the
        // rows, the UPDATE stamps the unstamped ones, and the join returns every picked row.
        let rows = sqlx::query(concat!(
            "WITH picked AS (
                 SELECT r.ctid AS rid, m.seq FROM message_recipients r
                   JOIN messages m ON m.id = r.message_id
                  WHERE r.acked_at IS NULL AND ",
            inbox_rows!(),
            "     AND ($3::uuid IS NULL OR m.project_id = $3)
                  AND ($4::uuid IS NULL OR m.task_id = $4)
                  AND ($5::text IS NULL OR m.importance = $5)
                  AND ($8::bigint IS NULL
                       OR (CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                          >= $8)
                  ORDER BY m.seq LIMIT $6
             ),
             stamped AS (
                 UPDATE message_recipients r SET delivered_at = $7
                   FROM picked p WHERE r.ctid = p.rid AND r.delivered_at IS NULL
                 RETURNING r.message_id
             )
             SELECT ",
            message_cols!(),
            ", COALESCE(r.delivered_at, $7) AS r_delivered_at, r.read_at AS r_read_at
               FROM picked p
               JOIN message_recipients r ON r.ctid = p.rid
               JOIN messages m ON m.id = r.message_id
              ORDER BY p.seq"
        ))
        .bind(agent)
        .bind(session)
        .bind(filter.project.map(|p| p.as_uuid()))
        .bind(filter.task.map(|t| t.as_uuid()))
        .bind(filter.importance.map(|i| i.as_str()))
        .bind(filter.limit.map(i64::from))
        .bind(now)
        .bind(filter.min_importance.map(|i| i.rank()))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter()
            .map(|row| {
                Ok(InboxItem {
                    message: message_from(row)?,
                    delivered_at: row.try_get("r_delivered_at")?,
                    read_at: row.try_get("r_read_at")?,
                })
            })
            .collect()
    }

    async fn ack_messages(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        update_owned(
            &self.pool,
            to,
            ids,
            now,
            concat!(
                "UPDATE message_recipients
                    SET acked_at = $3, acked_by_session_id = $2::uuid,
                        delivered_at = COALESCE(delivered_at, $3)
                  WHERE message_id = ANY($4) AND acked_at IS NULL AND ",
                owned_rows!()
            ),
        )
        .await
    }

    async fn mark_read(
        &self,
        to: Recipient,
        ids: &[MessageId],
        now: OffsetDateTime,
    ) -> StoreResult<u64> {
        update_owned(
            &self.pool,
            to,
            ids,
            now,
            concat!(
                "UPDATE message_recipients
                    SET read_at = $3, delivered_at = COALESCE(delivered_at, $3)
                  WHERE message_id = ANY($4) AND read_at IS NULL AND ",
                owned_rows!()
            ),
        )
        .await
    }

    async fn unread_count(
        &self,
        to: Recipient,
        importance: Option<Importance>,
    ) -> StoreResult<u64> {
        let (agent, session) = recipient_binds(to);
        let n: i64 = sqlx::query_scalar(concat!(
            "SELECT (SELECT COUNT(*) FROM message_recipients r
                     JOIN messages m ON m.id = r.message_id
                     WHERE r.acked_at IS NULL AND ",
            inbox_rows!(),
            " AND ($3::text IS NULL OR m.importance = $3)) + (SELECT COUNT(*) FROM messages m WHERE ",
            pending_messages!(),
            " AND ($3::text IS NULL OR m.importance = $3))"
        ))
        .bind(agent)
        .bind(session)
        .bind(importance.map(|i| i.as_str()))
        .fetch_one(&self.pool)
        .await?;
        Ok(n as u64)
    }

    async fn search_messages(
        &self,
        query: &str,
        project: Option<ProjectId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE m.search @@ plainto_tsquery('simple', $1)
               AND ($2::uuid IS NULL OR m.project_id = $2)
             ORDER BY m.seq DESC LIMIT $3"
        ))
        .bind(query)
        .bind(project.map(|p| p.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    async fn task_thread(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m WHERE m.task_id = $1 ORDER BY m.seq"
        ))
        .bind(task.as_uuid())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    async fn task_thread_page(
        &self,
        task: TaskId,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE m.task_id = $1
               AND ($2::uuid IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = $2))
             ORDER BY m.seq DESC LIMIT $3"
        ))
        .bind(task.as_uuid())
        .bind(before.map(|b| b.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    async fn list_messages(
        &self,
        project: Option<ProjectId>,
        before: Option<MessageId>,
        limit: u32,
    ) -> StoreResult<Vec<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE ($1::uuid IS NULL OR m.project_id = $1)
               AND ($2::uuid IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = $2))
             ORDER BY m.seq DESC LIMIT $3"
        ))
        .bind(project.map(|p| p.as_uuid()))
        .bind(before.map(|b| b.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    async fn human_attention(&self, limit: u32) -> StoreResult<Vec<Message>> {
        sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            " FROM messages m
             WHERE (m.importance IN ('high', 'urgent') OR m.options IS NOT NULL)
               AND m.kind <> 'plan'
               AND (EXISTS (SELECT 1 FROM message_recipients r
                            WHERE r.message_id = m.id AND r.recipient_agent_id IS NULL
                              AND r.recipient_session_id IS NULL AND r.acked_at IS NULL)
                    OR (",
            pending_messages!(),
            "))
             ORDER BY m.seq LIMIT $2"
        ))
        .bind(Option::<Uuid>::None)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(message_from)
        .collect()
    }

    async fn urgent_attention_tasks(&self) -> StoreResult<Vec<TaskId>> {
        sqlx::query(concat!(
            "SELECT DISTINCT m.task_id FROM messages m
             WHERE m.importance = 'urgent' AND m.kind <> 'plan' AND m.task_id IS NOT NULL
               AND (EXISTS (SELECT 1 FROM message_recipients r
                            WHERE r.message_id = m.id AND r.recipient_agent_id IS NULL
                              AND r.recipient_session_id IS NULL AND r.acked_at IS NULL)
                    OR (",
            pending_messages!(),
            "))
             ORDER BY m.task_id"
        ))
        .bind(Option::<Uuid>::None)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| Ok(row.try_get::<Uuid, _>("task_id")?.into()))
        .collect()
    }

    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let row = sqlx::query(
                "SELECT COUNT(*) AS n_rows, COUNT(delivered_at) AS n_delivered,
                        COUNT(read_at) AS n_read,
                        EXISTS (SELECT 1 FROM messages r WHERE r.reply_to = $1) AS replied
                 FROM message_recipients WHERE message_id = $1",
            )
            .bind(id.as_uuid())
            .fetch_one(&self.pool)
            .await?;
            out.push(MessageReceipt {
                id: *id,
                recipients: count(row.try_get("n_rows")?),
                delivered: count(row.try_get("n_delivered")?),
                read: count(row.try_get("n_read")?),
                replied: row.try_get("replied")?,
            });
        }
        Ok(out)
    }

    async fn insert_usage(
        &self,
        batch: &UsageBatch<'_>,
        pricer: &dyn Pricer,
    ) -> StoreResult<UsageWritten> {
        let mut written = UsageWritten::default();
        let mut tx = begin(&self.pool).await?;
        let agent = live_agent(&mut tx, batch.agent.id).await?;
        let project = match batch.agent.project_id {
            Some(p) => Some(live_project(&mut tx, p).await?),
            None => None,
        };
        for r in batch.records {
            let id = UsageId::new();
            let priced = pricer.price(&r.model, r.speed.as_deref(), &r.counts);
            let row = sqlx::query(
                "INSERT INTO usage_records (id, harness, dedupe_key, session_id, agent_id,
                     project_id, token_id, model, input_tokens, output_tokens,
                     cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
                     reasoning_tokens, speed, billing, cost_micros, price_ref, parser,
                     harness_session_id, occurred_at, received_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                         $17, $18, $19, $20, $21, $22)
                 ON CONFLICT (harness, dedupe_key) DO UPDATE SET
                     input_tokens = GREATEST(usage_records.input_tokens, excluded.input_tokens),
                     output_tokens = GREATEST(usage_records.output_tokens,
                                              excluded.output_tokens),
                     cache_write_5m_tokens = GREATEST(usage_records.cache_write_5m_tokens,
                                                      excluded.cache_write_5m_tokens),
                     cache_write_1h_tokens = GREATEST(usage_records.cache_write_1h_tokens,
                                                      excluded.cache_write_1h_tokens),
                     cache_read_tokens = GREATEST(usage_records.cache_read_tokens,
                                                  excluded.cache_read_tokens),
                     reasoning_tokens = GREATEST(usage_records.reasoning_tokens,
                                                 excluded.reasoning_tokens)
                 WHERE usage_records.token_id = excluded.token_id
                 RETURNING id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                           cache_write_1h_tokens, cache_read_tokens, reasoning_tokens",
            )
            .bind(id.as_uuid())
            .bind(&batch.agent.harness)
            .bind(&r.key)
            .bind(batch.session.as_uuid())
            .bind(agent.as_uuid())
            .bind(project.map(|p| p.as_uuid()))
            .bind(batch.token.as_uuid())
            .bind(&r.model)
            .bind(r.counts.input)
            .bind(r.counts.output)
            .bind(r.counts.cache_write_5m)
            .bind(r.counts.cache_write_1h)
            .bind(r.counts.cache_read)
            .bind(r.counts.reasoning)
            .bind(&r.speed)
            .bind(r.billing.as_str())
            .bind(priced.as_ref().map(|p| p.cost_micros))
            .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
            .bind(batch.parser)
            .bind(batch.harness_session_id)
            .bind(r.occurred_at)
            .bind(batch.now)
            .fetch_optional(&mut *tx)
            .await?;
            // No row: another token already holds this key. Its counts are not ours to merge.
            let Some(row) = row else {
                written.duplicate += 1;
                continue;
            };
            let stored: UsageId = row.try_get::<Uuid, _>("id")?.into();
            if stored == id {
                written.inserted += 1;
                let tasks = held_tasks(&mut tx, batch.session, r.occurred_at).await?;
                let parts = tasks.len().max(1) as i64;
                let tasks: Vec<Option<Uuid>> = if tasks.is_empty() {
                    vec![None]
                } else {
                    tasks.into_iter().map(Some).collect()
                };
                for task in tasks {
                    sqlx::query(
                        "INSERT INTO usage_allocations (usage_id, task_id, parts)
                         VALUES ($1, $2, $3)",
                    )
                    .bind(id.as_uuid())
                    .bind(task)
                    .bind(parts)
                    .execute(&mut *tx)
                    .await?;
                }
            } else {
                written.duplicate += 1;
                let model: String = row.try_get("model")?;
                let speed: Option<String> = row.try_get("speed")?;
                let priced = pricer.price(&model, speed.as_deref(), &counts_from(&row)?);
                sqlx::query(
                    "UPDATE usage_records SET cost_micros = $1, price_ref = $2 WHERE id = $3",
                )
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(stored.as_uuid())
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(written)
    }

    async fn get_usage(&self, harness: &str, key: &str) -> StoreResult<Option<StoredUsage>> {
        let Some(row) = sqlx::query(
            "SELECT id, harness, session_id, agent_id, project_id, model, input_tokens,
                    output_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
                    cache_read_tokens, reasoning_tokens, speed, billing, cost_micros, price_ref,
                    parser, harness_session_id, occurred_at, received_at
             FROM usage_records WHERE harness = $1 AND dedupe_key = $2",
        )
        .bind(harness)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let id: Uuid = row.try_get("id")?;
        let allocations = sqlx::query(
            "SELECT task_id, parts FROM usage_allocations
             WHERE usage_id = $1 ORDER BY COALESCE(task_id::text, '')",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|a| Ok((opt_id(a, "task_id")?, a.try_get("parts")?)))
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(Some(StoredUsage {
            id: id.into(),
            harness: row.try_get("harness")?,
            session: row.try_get::<Uuid, _>("session_id")?.into(),
            agent: row.try_get::<Uuid, _>("agent_id")?.into(),
            project: opt_id(&row, "project_id")?,
            model: row.try_get("model")?,
            counts: counts_from(&row)?,
            speed: row.try_get("speed")?,
            billing: parse_text(row.try_get("billing")?)?,
            cost_micros: row.try_get("cost_micros")?,
            price_ref: row.try_get("price_ref")?,
            parser: row.try_get("parser")?,
            harness_session_id: row.try_get("harness_session_id")?,
            occurred_at: row.try_get("occurred_at")?,
            received_at: row.try_get("received_at")?,
            allocations,
        }))
    }

    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        let (mode, task) = match filter.task {
            None => (0_i32, None),
            Some(TaskScope::NoTask) => (1, None),
            Some(TaskScope::Task { id, subtasks }) => (if subtasks { 3 } else { 2 }, Some(id)),
        };
        sqlx::query(usage_summary_sql(group))
            .bind(filter.from)
            .bind(filter.to)
            .bind(filter.project.map(|p| p.as_uuid()))
            .bind(filter.agent.map(|a| a.as_uuid()))
            .bind(filter.harness.as_deref())
            .bind(filter.host.as_deref())
            .bind(filter.model.as_deref())
            .bind(filter.billing.map(|b| b.as_str()))
            .bind(mode)
            .bind(task.map(|t| t.as_uuid()))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|r| {
                Ok(UsageRow {
                    key: r.try_get("key")?,
                    requests: r.try_get("requests")?,
                    sessions: r.try_get("sessions")?,
                    input: r.try_get("input")?,
                    output: r.try_get("output")?,
                    cache_write: r.try_get("cache_write")?,
                    cache_read: r.try_get("cache_read")?,
                    cost_micros: r.try_get("cost_micros")?,
                    unpriced: r.try_get("unpriced")?,
                    estimated: r.try_get("estimated")?,
                    estimated_cost_micros: r.try_get("estimated_cost_micros")?,
                })
            })
            .collect()
    }

    async fn usage_to_reprice(
        &self,
        since: Option<OffsetDateTime>,
        unpriced_only: bool,
        after: Option<UsageId>,
        limit: u32,
    ) -> StoreResult<Vec<RepriceRow>> {
        sqlx::query(
            "SELECT id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                    cache_write_1h_tokens, cache_read_tokens, reasoning_tokens
             FROM usage_records
             WHERE ($1::timestamptz IS NULL OR occurred_at >= $1)
               AND (NOT $2 OR cost_micros IS NULL)
               AND ($3::uuid IS NULL OR id > $3)
             ORDER BY id LIMIT $4",
        )
        .bind(since)
        .bind(unpriced_only)
        .bind(after.map(|a| a.as_uuid()))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| {
            Ok(RepriceRow {
                id: r.try_get::<Uuid, _>("id")?.into(),
                model: r.try_get("model")?,
                speed: r.try_get("speed")?,
                counts: counts_from(r)?,
            })
        })
        .collect()
    }

    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()> {
        let mut tx = self.pool.begin().await?;
        for (id, priced) in costs {
            sqlx::query("UPDATE usage_records SET cost_micros = $1, price_ref = $2 WHERE id = $3")
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(id.as_uuid())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// The aggregate statement for `group` (binds: from, to, project, agent, harness, host,
/// model, billing, task mode 0 none / 1 no task / 2 task / 3 task and subtasks, task id).
macro_rules! usage_sql {
    ($key:literal, $group_by:literal) => {
        concat!(
            "WITH RECURSIVE tree(id) AS (
                 SELECT $10::uuid UNION ALL
                 SELECT t.id FROM tasks t JOIN tree ON t.parent_id = tree.id)
             SELECT ",
            $key,
            " AS key,
                    COUNT(DISTINCT r.id) AS requests,
                    COUNT(DISTINCT r.session_id) AS sessions,
                    COALESCE(SUM(r.input_tokens::float8 / a.parts), 0)::float8 AS input,
                    COALESCE(SUM(r.output_tokens::float8 / a.parts), 0)::float8 AS output,
                    COALESCE(SUM((r.cache_write_5m_tokens + r.cache_write_1h_tokens)::float8
                                 / a.parts), 0)::float8 AS cache_write,
                    COALESCE(SUM(r.cache_read_tokens::float8 / a.parts), 0)::float8
                        AS cache_read,
                    COALESCE(SUM(r.cost_micros::float8 / a.parts), 0)::float8 AS cost_micros,
                    COUNT(DISTINCT CASE WHEN r.cost_micros IS NULL THEN r.id END) AS unpriced,
                    COUNT(DISTINCT CASE WHEN r.billing <> 'api' THEN r.id END) AS estimated,
                    COALESCE(SUM(CASE WHEN r.billing <> 'api'
                                      THEN r.cost_micros::float8 / a.parts END), 0)::float8
                        AS estimated_cost_micros
             FROM usage_records r
             JOIN usage_allocations a ON a.usage_id = r.id
             JOIN agents g ON g.id = r.agent_id
             WHERE ($1::timestamptz IS NULL OR r.occurred_at >= $1)
               AND ($2::timestamptz IS NULL OR r.occurred_at < $2)
               AND ($3::uuid IS NULL OR COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id) = $3)
               AND ($4::uuid IS NULL OR COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id) = $4)
               AND ($5::text IS NULL OR r.harness = $5)
               AND ($6::text IS NULL OR g.host = $6)
               AND ($7::text IS NULL OR r.model = $7)
               AND ($8::text IS NULL OR r.billing = $8)
               AND ($9::int = 0
                    OR ($9 = 1 AND a.task_id IS NULL)
                    OR ($9 = 2 AND a.task_id = $10)
                    OR ($9 = 3 AND a.task_id IN (SELECT id FROM tree)))",
            $group_by
        )
    };
}

fn usage_summary_sql(group: UsageGroup) -> &'static str {
    match group {
        UsageGroup::Total => usage_sql!("NULL::text", ""),
        UsageGroup::Project => usage_sql!(
            "COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id)::text",
            " GROUP BY 1"
        ),
        UsageGroup::Task => usage_sql!("a.task_id::text", " GROUP BY 1"),
        UsageGroup::Agent => usage_sql!(
            "COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id)::text",
            " GROUP BY 1"
        ),
        UsageGroup::Harness => usage_sql!("r.harness", " GROUP BY 1"),
        UsageGroup::Host => usage_sql!("g.host", " GROUP BY 1"),
        UsageGroup::Model => usage_sql!("r.model", " GROUP BY 1"),
        UsageGroup::Day => usage_sql!(
            "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')",
            " GROUP BY 1"
        ),
        UsageGroup::Hour => usage_sql!(
            "to_char(r.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24')",
            " GROUP BY 1"
        ),
    }
}

fn counts_from(row: &PgRow) -> StoreResult<UsageCounts> {
    Ok(UsageCounts {
        input: row.try_get("input_tokens")?,
        output: row.try_get("output_tokens")?,
        cache_write_5m: row.try_get("cache_write_5m_tokens")?,
        cache_write_1h: row.try_get("cache_write_1h_tokens")?,
        cache_read: row.try_get("cache_read_tokens")?,
        reasoning: row.try_get("reasoning_tokens")?,
    })
}

/// The tasks `session` held at `at`: claimed by it (a `claimed`, which covers a resume and
/// a same-agent takeover, or a `lease_expired_takeover`) at or before `at`, with no release,
/// finish or claim by another session after that claim and up to `at`. A session that
/// re-claimed a task it still held has two qualifying claims, hence `DISTINCT`.
async fn held_tasks(
    conn: &mut PgConnection,
    session: SessionId,
    at: OffsetDateTime,
) -> StoreResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT e.task_id FROM task_events e
         WHERE e.kind IN ('claimed', 'lease_expired_takeover')
           AND e.actor_session_id = $1 AND e.created_at <= $2
           AND NOT EXISTS (SELECT 1 FROM task_events x
             WHERE x.task_id = e.task_id AND x.created_at > e.created_at
               AND x.created_at <= $2
               AND (x.kind IN ('released', 'done', 'cancelled', 'force_released')
                    OR (x.kind IN ('claimed', 'lease_expired_takeover')
                        AND x.actor_session_id IS DISTINCT FROM $1)))",
    )
    .bind(session.as_uuid())
    .bind(at)
    .fetch_all(conn)
    .await?)
}

fn count(n: i64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Inserts the `tasks` row of `task` as given (ids already resolved through merges).
async fn insert_task_row(
    tx: &mut PgConnection,
    task: &Task,
    token: Option<TokenId>,
) -> StoreResult<()> {
    let (by_agent, by_session) = task.created_by.ids();
    sqlx::query(
        "INSERT INTO tasks
             (id, project_id, parent_id, title, body, status, owner_session_id,
              owner_agent_id, lease_expires_at, lease_epoch, lease_ttl_secs,
              eligible_harness, eligible_host, created_by_agent_id, created_by_session_id,
              token_id, created_at, updated_at, version, requires_plan, plan_state,
              sanctioned, request_depth, origin_task_id, request_chain,
              request_dedupe_key, delivery_stage)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                 $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27)",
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
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Writes a new task's rows (the task, its extra projects, its first event and message)
/// inside the caller's transaction.
async fn write_task_rows(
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

async fn find_request_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    from: AgentId,
    project: ProjectId,
    dedupe_key: &str,
    since: OffsetDateTime,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
           WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)
             AND project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $2), $2)
             AND request_dedupe_key = $3
             AND created_at >= $4
           ORDER BY created_at DESC, id DESC LIMIT 1"
    ))
    .bind(from.as_uuid())
    .bind(project.as_uuid())
    .bind(dedupe_key)
    .bind(since)
    .fetch_optional(ex)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

async fn count_requests_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= $2",
    )
    .bind(from.as_uuid())
    .bind(since)
    .fetch_one(ex)
    .await?;
    to_u32(n)
}

async fn oldest_request_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<Option<OffsetDateTime>> {
    Ok(sqlx::query_scalar(
        "SELECT MIN(created_at) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= $2",
    )
    .bind(from.as_uuid())
    .bind(since)
    .fetch_one(ex)
    .await?)
}

async fn count_pending_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    project: ProjectId,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)
            AND status = 'requested'",
    )
    .bind(project.as_uuid())
    .fetch_one(ex)
    .await?;
    to_u32(n)
}
