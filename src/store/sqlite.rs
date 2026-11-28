//! `Store` on SQLite. Ids are stored as hyphenated UUID text and timestamps as fixed-width
//! UTC RFC3339 text (see `ts`), so both compare correctly in SQL.

use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqliteConnection, SqlitePool};
use time::{Duration as TimeDuration, OffsetDateTime};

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

/// The columns `enrollment_from` reads (a macro so queries can `concat!` it statically).
macro_rules! enrollment_cols {
    () => {
        "id, kind, label, host, status, token_id, created_at, expires_at, approved_at, requester_ip"
    };
}

/// Write transactions take the write lock up front, so a read-then-update inside one is
/// serialised against every other writer (and waits on `busy_timeout` instead of failing
/// with a lock-upgrade error).
const BEGIN_WRITE: &str = "BEGIN IMMEDIATE";

pub struct SqliteStore {
    pool: SqlitePool,
}

impl SqliteStore {
    /// Opens (creating if missing) the database at `url` and runs migrations.
    /// In-memory URLs get a single, never-recycled connection so the data survives.
    pub async fn connect(url: &str) -> StoreResult<Self> {
        let in_memory = url.contains(":memory:") || url.contains("mode=memory");
        let mut opts = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let mut pool = SqlitePoolOptions::new();
        if in_memory {
            pool = pool
                .max_connections(1)
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None);
        } else {
            opts = opts.journal_mode(SqliteJournalMode::Wal);
        }
        Self::from_pool(pool.connect_with(opts).await?).await
    }

    /// Wraps an existing pool and runs migrations.
    pub async fn from_pool(pool: SqlitePool) -> StoreResult<Self> {
        sqlx::migrate!("migrations/sqlite").run(&pool).await?;
        Ok(Self { pool })
    }
}

/// Fixed-width timestamp text: `2026-11-27T09:00:00.000000Z`.
mod ts {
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

fn uuid_of<T: From<uuid::Uuid>>(s: &str) -> StoreResult<T> {
    uuid::Uuid::parse_str(s)
        .map(T::from)
        .map_err(|e| StoreError::Corrupt(format!("{s}: {e}")))
}

fn opt_uuid<T: From<uuid::Uuid>>(row: &SqliteRow, col: &str) -> StoreResult<Option<T>> {
    let v: Option<&str> = row.try_get(col)?;
    v.map(uuid_of).transpose()
}

fn parse_text<T: FromStr<Err = String>>(s: &str) -> StoreResult<T> {
    s.parse().map_err(StoreError::Corrupt)
}

fn project_from(row: &SqliteRow) -> StoreResult<Project> {
    Ok(Project {
        id: uuid_of(row.try_get("id")?)?,
        key: row.try_get("key")?,
        display_name: row.try_get("display_name")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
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

/// The project `id` now is: itself, or the project a merge folded it into.
async fn live_project(c: &mut SqliteConnection, id: ProjectId) -> StoreResult<ProjectId> {
    let live: String =
        sqlx::query_scalar("SELECT COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)")
            .bind(id.to_string())
            .fetch_one(&mut *c)
            .await?;
    uuid_of(&live)
}

/// The agent `id` now is: itself, or the agent a merge folded it into.
async fn live_agent(c: &mut SqliteConnection, id: AgentId) -> StoreResult<AgentId> {
    let live: String =
        sqlx::query_scalar("SELECT COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)")
            .bind(id.to_string())
            .fetch_one(&mut *c)
            .await?;
    uuid_of(&live)
}

async fn live_actor(c: &mut SqliteConnection, actor: Actor) -> StoreResult<Actor> {
    Ok(match actor {
        Actor::Agent(a, s) => Actor::Agent(live_agent(c, a).await?, s),
        Actor::Human => Actor::Human,
    })
}

/// `task` with every project and agent id it stores resolved (see `merge_project`'s rule):
/// its project, its creator, and the projects of its request chain.
async fn live_task(c: &mut SqliteConnection, task: &Task) -> StoreResult<Task> {
    let mut live = task.clone();
    live.project_id = live_project(c, task.project_id).await?;
    live.created_by = live_actor(c, task.created_by).await?;
    for p in &mut live.request_chain {
        *p = live_project(c, *p).await?;
    }
    Ok(live)
}

/// `m` with every project and agent id it stores resolved (see `merge_project`'s rule).
async fn live_message(c: &mut SqliteConnection, m: &Message) -> StoreResult<Message> {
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
async fn live_claim(c: &mut SqliteConnection, req: &ClaimRequest) -> StoreResult<ClaimRequest> {
    let mut req = req.clone();
    req.claimant.agent = live_agent(c, req.claimant.agent).await?;
    if let Some(p) = req.claimant.project {
        req.claimant.project = Some(live_project(c, p).await?);
    }
    Ok(req)
}

/// Moves everything of project `src` into `dst` (both ids as text) and leaves `src` as a
/// redirect row (`merged_into`, key `merged/<id>`). An agent of `src` whose host and harness
/// `dst` already has is folded into that agent; the others move with their cursors.
///
/// **Rule:** every write that stores a project or agent id resolves `merged_into` (the
/// `live_*` helpers, or `COALESCE` in the statement) inside the transaction that stores it:
/// messages (project, project and agent recipients, sender), tasks (project, participating
/// projects, creator), claims and owners, event actors, agents' home projects and cursors,
/// sessions. A write transaction here takes the database's write lock up front, so no
/// adoption can land between that resolution and the insert. A value that slipped past
/// the services (an id resolved before the merge committed) therefore never lands on a
/// retired row.
async fn merge_project(
    c: &mut SqliteConnection,
    src: &str,
    dst: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let run = |sql: &'static str| sqlx::query(sql).bind(src).bind(dst);
    // First, while every cursor still points at `src`, give each of its agents a recipient
    // row for every project or task message still due to it: once messages and cursors move
    // (or an agent is folded into one whose cursor is further on), `seq > acked_seq` would
    // no longer find them, and unread mail would vanish. The target's agents (the survivors
    // of any fold) get theirs too, while each is still a separate recipient: "already has a
    // receipt" is per original recipient, so one agent's acked copy never stands in for
    // another's pending one.
    let agents: Vec<String> =
        sqlx::query_scalar("SELECT id FROM agents WHERE project_id = ?1 OR project_id = ?2")
            .bind(src)
            .bind(dst)
            .fetch_all(&mut *c)
            .await?;
    for agent in &agents {
        materialize_agent(&mut *c, agent).await?;
    }
    run("UPDATE tasks SET project_id = ?2 WHERE project_id = ?1")
        .execute(&mut *c)
        .await?;
    run("DELETE FROM task_projects WHERE project_id = ?1
           AND task_id IN (SELECT task_id FROM task_projects WHERE project_id = ?2)")
    .execute(&mut *c)
    .await?;
    run("UPDATE task_projects SET project_id = ?2 WHERE project_id = ?1")
        .execute(&mut *c)
        .await?;
    // A participating project that is now the lead project is not listed twice.
    sqlx::query(
        "DELETE FROM task_projects
         WHERE project_id = (SELECT t.project_id FROM tasks t WHERE t.id = task_projects.task_id)",
    )
    .execute(&mut *c)
    .await?;
    run("UPDATE messages SET project_id = ?2 WHERE project_id = ?1")
        .execute(&mut *c)
        .await?;
    run("UPDATE messages SET to_id = ?2 WHERE to_kind = 'project' AND to_id = ?1")
        .execute(&mut *c)
        .await?;

    let pairs = sqlx::query(
        "SELECT a.id AS from_id, b.id AS to_id FROM agents a
           LEFT JOIN agents b ON b.project_id = ?2 AND b.host = a.host AND b.harness = a.harness
          WHERE a.project_id = ?1",
    )
    .bind(src)
    .bind(dst)
    .fetch_all(&mut *c)
    .await?;
    for row in pairs {
        let from: String = row.try_get("from_id")?;
        let to: Option<String> = row.try_get("to_id")?;
        let Some(to) = to else {
            sqlx::query("UPDATE agents SET project_id = ?2 WHERE id = ?1")
                .bind(&from)
                .bind(dst)
                .execute(&mut *c)
                .await?;
            // Its due mail is materialised above; like a new agent of `dst`, it starts after
            // the newest message rather than inheriting `dst`'s history.
            sqlx::query(
                "UPDATE agent_cursors
                    SET project_id = ?2,
                        acked_seq = (SELECT COALESCE(MAX(seq), 0) FROM messages)
                  WHERE agent_id = ?1 AND project_id = ?3",
            )
            .bind(&from)
            .bind(dst)
            .bind(src)
            .execute(&mut *c)
            .await?;
            continue;
        };
        for sql in [
            // The folded id keeps resolving to the survivor (and so do ids folded into it).
            "UPDATE agents SET merged_into = ?2 WHERE id = ?1 OR merged_into = ?1",
            // Live state follows the survivor: running sessions, and who holds or created a
            // task (what claims and thread delivery check). History and mail are never
            // rewritten: task events, messages and receipts keep the folded id, which reads
            // resolve through `agents.merged_into` (labels, the survivor's inbox).
            "UPDATE sessions SET agent_id = ?2 WHERE agent_id = ?1",
            "UPDATE tasks SET owner_agent_id = ?2 WHERE owner_agent_id = ?1",
            "UPDATE tasks SET created_by_agent_id = ?2 WHERE created_by_agent_id = ?1",
            "DELETE FROM agent_cursors WHERE agent_id = ?1",
        ] {
            sqlx::query(sql)
                .bind(&from)
                .bind(&to)
                .execute(&mut *c)
                .await?;
        }
    }
    sqlx::query("DELETE FROM agent_cursors WHERE project_id = ?")
        .bind(src)
        .execute(&mut *c)
        .await?;
    carry_settings(&mut *c, src, dst, now).await?;
    run("UPDATE project_aliases SET project_id = ?2 WHERE project_id = ?1")
        .execute(&mut *c)
        .await?;
    merge_delivery(&mut *c, src, dst).await?;
    run("UPDATE projects SET merged_into = ?2 WHERE merged_into = ?1")
        .execute(&mut *c)
        .await?;
    run(
        "UPDATE projects SET key = 'merged/' || id, merged_into = ?2, local_host = NULL,
            local_folder = NULL, adopt_key = NULL
         WHERE id = ?1",
    )
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Moves the folded project `src`'s settings to `dst` (both scopes are project ids): a key
/// `dst` does not set takes `src`'s value, a key both set keeps `dst`'s. Each change is
/// recorded (actor `merge`): every `src` row as cleared there, every carried row as set on
/// `dst`.
async fn carry_settings(
    c: &mut SqliteConnection,
    src: &str,
    dst: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    for sql in [
        "INSERT INTO setting_events (scope, key, value, previous, at, actor)
         SELECT ?1, key, NULL, value, ?3, 'merge' FROM settings WHERE scope = ?1 ORDER BY key",
        "INSERT INTO setting_events (scope, key, value, previous, at, actor)
         SELECT ?2, s.key, s.value, NULL, ?3, 'merge' FROM settings s
          WHERE s.scope = ?1
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope = ?2 AND d.key = s.key)
          ORDER BY s.key",
        "UPDATE settings SET scope = ?2
          WHERE scope = ?1
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope = ?2 AND d.key = settings.key)",
        "DELETE FROM settings WHERE scope = ?1",
    ] {
        sqlx::query(sql)
            .bind(src)
            .bind(dst)
            .bind(ts::enc(now))
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// The `scope` column value for `scope`, a project resolved to its survivor; `None` for an
/// unknown project.
async fn setting_scope(
    c: &mut SqliteConnection,
    scope: SettingScope,
) -> StoreResult<Option<String>> {
    match scope {
        SettingScope::User => Ok(Some(scope.db_key())),
        SettingScope::Project(p) => Ok(sqlx::query_scalar(
            "SELECT COALESCE(merged_into, id) FROM projects WHERE id = ?",
        )
        .bind(p.to_string())
        .fetch_optional(&mut *c)
        .await?),
    }
}

fn json_of(s: &str) -> StoreResult<serde_json::Value> {
    serde_json::from_str(s).map_err(|e| StoreError::Corrupt(format!("setting value: {e}")))
}

/// Reads agent columns, optionally prefixed (`a_id`, ...) for joined rows.
fn agent_from(row: &SqliteRow, p: &str) -> StoreResult<Agent> {
    let project: Option<&str> = row.try_get(format!("{p}project_id").as_str())?;
    Ok(Agent {
        id: uuid_of(row.try_get(format!("{p}id").as_str())?)?,
        project_id: project.map(uuid_of).transpose()?,
        host: row.try_get(format!("{p}host").as_str())?,
        harness: row.try_get(format!("{p}harness").as_str())?,
        created_at: ts::dec(row.try_get(format!("{p}created_at").as_str())?)?,
    })
}

fn opt_ts(row: &SqliteRow, col: &str) -> StoreResult<Option<OffsetDateTime>> {
    let text: Option<&str> = row.try_get(col)?;
    text.map(ts::dec).transpose()
}

fn session_from(row: &SqliteRow) -> StoreResult<Session> {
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
    })
}

/// A request chain as a JSON array of project id strings.
fn request_chain_json(chain: &[ProjectId]) -> String {
    serde_json::Value::from(chain.iter().map(ToString::to_string).collect::<Vec<_>>()).to_string()
}

fn attempt_from(row: &SqliteRow) -> StoreResult<WakeAttempt> {
    Ok(WakeAttempt {
        id: uuid_of(row.try_get("id")?)?,
        kind: parse_text(row.try_get("kind")?)?,
        trigger: parse_text(row.try_get("trigger")?)?,
        task_id: opt_uuid(row, "task_id")?,
        session_id: opt_uuid(row, "session_id")?,
        from_agent_id: opt_uuid(row, "from_agent_id")?,
        runner_id: opt_uuid(row, "runner_id")?,
        run_id: opt_uuid(row, "run_id")?,
        outcome: parse_text(row.try_get("outcome")?)?,
        detail: row.try_get("detail")?,
        pr_url: row.try_get("pr_url")?,
        at: ts::dec(row.try_get("created_at")?)?,
    })
}

fn task_from(row: &SqliteRow) -> StoreResult<Task> {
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
    })
}

fn block_from(row: &SqliteRow) -> StoreResult<Option<BlockDetail>> {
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
    }))
}

/// The columns `delivery_from` reads.
macro_rules! delivery_cols {
    () => {
        "project_id, stages, repo, github_enabled, release_source, tag_pattern, deploy_source,
         required_environment, updated_at"
    };
}

fn delivery_from(row: &SqliteRow) -> StoreResult<ProjectDelivery> {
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

/// `merge_project`'s delivery part. The surviving project keeps its own stage settings; one
/// without any takes the folded project's stages (with its own repo and sources, derived
/// from its key). PR links, the signal log, release versions and the webhook follow; where
/// the survivor already has the same delivery id, version or a webhook, its own wins (the
/// folded signal keeps its row without the delivery id). The caller recomputes the
/// survivor's `delivering` tasks against its stages after the commit.
async fn merge_delivery(c: &mut SqliteConnection, src: &str, dst: &str) -> StoreResult<()> {
    let folded = sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE project_id = ?"
    ))
    .bind(src)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()?;
    let survivor_has: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM project_delivery WHERE project_id = ?)")
            .bind(dst)
            .fetch_one(&mut *c)
            .await?;
    if let Some(from) = folded
        && !survivor_has
    {
        let project = sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE id = ?"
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
        "DELETE FROM project_delivery WHERE project_id = ?1",
        "UPDATE task_prs SET project_id = ?2 WHERE project_id = ?1",
        "UPDATE delivery_signals
            SET project_id = ?2,
                delivery_id = CASE WHEN delivery_id IN (SELECT d.delivery_id
                                                          FROM delivery_signals d
                                                         WHERE d.project_id = ?2
                                                           AND d.delivery_id IS NOT NULL)
                                   THEN NULL ELSE delivery_id END
          WHERE project_id = ?1",
        "DELETE FROM delivery_versions WHERE project_id = ?1
           AND version IN (SELECT version FROM delivery_versions WHERE project_id = ?2)",
        "UPDATE delivery_versions SET project_id = ?2 WHERE project_id = ?1",
        "DELETE FROM delivery_hooks WHERE project_id = ?1
           AND EXISTS (SELECT 1 FROM delivery_hooks WHERE project_id = ?2)",
        "UPDATE delivery_hooks SET project_id = ?2 WHERE project_id = ?1",
        "DELETE FROM github_health WHERE scope = ?1",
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
async fn upsert_delivery(c: &mut SqliteConnection, d: &ProjectDelivery) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO project_delivery
             (project_id, stages, repo, github_enabled, release_source, tag_pattern,
              deploy_source, required_environment, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (project_id) DO UPDATE
            SET stages = excluded.stages, repo = excluded.repo,
                github_enabled = excluded.github_enabled,
                release_source = excluded.release_source,
                tag_pattern = excluded.tag_pattern,
                deploy_source = excluded.deploy_source,
                required_environment = excluded.required_environment,
                updated_at = excluded.updated_at",
    )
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

/// The project's stored delivery settings.
async fn delivery_of(
    conn: &mut SqliteConnection,
    project: ProjectId,
) -> StoreResult<Option<ProjectDelivery>> {
    sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE project_id = ?"
    ))
    .bind(project.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()
}

/// A row's `delivery_stage`.
fn opt_stage(row: &SqliteRow) -> StoreResult<Option<DeliveryStage>> {
    row.try_get::<Option<&str>, _>("delivery_stage")?
        .map(parse_text)
        .transpose()
}

fn event_from(row: &SqliteRow) -> StoreResult<TaskEvent> {
    let payload: Option<&str> = row.try_get("payload")?;
    Ok(TaskEvent {
        id: uuid_of(row.try_get("id")?)?,
        task_id: uuid_of(row.try_get("task_id")?)?,
        at: ts::dec(row.try_get("created_at")?)?,
        actor: Actor::from_ids(
            opt_uuid(row, "actor_agent_id")?,
            opt_uuid(row, "actor_session_id")?,
        ),
        kind: parse_text(row.try_get("kind")?)?,
        note: row.try_get("note")?,
        payload: payload
            .map(serde_json::from_str)
            .transpose()
            .map_err(|e| StoreError::Corrupt(format!("event payload: {e}")))?,
    })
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

/// The task's stored workspace, as `workspace_change` reads it.
async fn stored_workspace(
    c: &mut SqliteConnection,
    task: TaskId,
) -> StoreResult<Option<StoredWorkspace>> {
    let row = sqlx::query(
        "SELECT host, path, branch, explicit, pin_session FROM task_workspaces WHERE task_id = ?",
    )
    .bind(task.to_string())
    .fetch_optional(&mut *c)
    .await?;
    row.map(|r| {
        Ok(StoredWorkspace {
            host: r.try_get("host")?,
            path: r.try_get("path")?,
            branch: r.try_get("branch")?,
            explicit: r.try_get("explicit")?,
            pin_session: opt_uuid(&r, "pin_session")?,
        })
    })
    .transpose()
}

async fn insert_event(
    conn: &mut SqliteConnection,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<()> {
    let (agent, session) = live_actor(&mut *conn, event.actor).await?.ids();
    sqlx::query(
        "INSERT INTO task_events
             (id, task_id, kind, actor_agent_id, actor_session_id, token_id, note, payload,
              created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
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
    Ok(())
}

/// Appends `event` to the task's history, then runs the parent rule up the tree (see
/// `parent_step`). Runs inside the write transaction of the task's change. Returns the task
/// on which this change recorded `children_complete` (it closed that task's last open
/// child): the parent, or an ancestor the parent rule finished its way up to.
async fn record_event(
    conn: &mut SqliteConnection,
    task: &Task,
    event: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<Option<TaskId>> {
    record_event_into(conn, task, event, token, &mut Vec::new()).await
}

/// `record_event`, adding to `moved` every ancestor the parent rule changed. A parent the
/// rule moved records its own event, which runs the rule for the grandparent in turn.
async fn record_event_into(
    conn: &mut SqliteConnection,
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
/// `children_complete` and moves a `claimed` parent to `review`. Under the write lock.
async fn parent_step(
    conn: &mut SqliteConnection,
    child: &Task,
    parent: TaskId,
    source: &TaskEvent,
    token: Option<TokenId>,
) -> StoreResult<ParentStep> {
    let Some(row) =
        sqlx::query("SELECT status, delivery_stage, project_id FROM tasks WHERE id = ?")
            .bind(parent.to_string())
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
        let project = uuid_of(row.try_get("project_id")?)?;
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
        "SELECT COUNT(*) FROM tasks WHERE parent_id = ? AND status NOT IN ('done', 'cancelled')",
    )
    .bind(parent.to_string())
    .fetch_one(&mut *conn)
    .await?;
    if open > 0 {
        return Ok(ParentStep::Unchanged);
    }
    let updated = match status {
        // Never a `done` row, so `done_at` / `acked_at` need no handling here.
        TaskStatus::Claimed => sqlx::query(concat!(
            "UPDATE tasks SET status = 'review', lease_expires_at = NULL,
                    version = version + 1, updated_at = ?
              WHERE id = ?
              RETURNING ",
            task_cols!()
        ))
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
    insert_event(conn, &children_complete_event(parent, source), token).await?;
    Ok(ParentStep::ChildrenComplete(updated))
}

/// `recompute_parent` applied to the `delivering` task `parent` (shown at `stage`), for the
/// change `source`: the row as moved and the event recording the move (not yet appended),
/// or `None` when it stays. The own stage is read from `task_stages` (see `ParentState`).
async fn follow_children(
    conn: &mut SqliteConnection,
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
                SET status = 'done', done_at = ?1, version = version + 1, updated_at = ?1
              WHERE id = ?2 AND status = 'delivering'
              RETURNING ",
            task_cols!()
        ))
        .bind(ts::enc(source.at))
        .bind(parent.to_string()),
        ParentMove::Stage(stage) => sqlx::query(PARENT_STAGE_SQL.as_str())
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

/// The parent rule's forward-only stage move. Binds: at, id, stage, stage rank.
static PARENT_STAGE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE tasks SET delivery_stage = ?3, version = version + 1, updated_at = ?1
          WHERE id = ?2 AND status = 'delivering' AND {STAGE_RANK_SQL} < ?4
          RETURNING {}",
        task_cols!()
    )
});

/// `unlink_pr`'s guarded clear. Binds: at, id.
/// A project's `delivering` tasks, deepest first (most ancestors), then by `(created_at,
/// id)`: children always come before their parents. Binds: project.
const DELIVERING_LEAF_FIRST_SQL: &str = "WITH RECURSIVE chain(id, up, depth) AS (
         SELECT id, parent_id, 0 FROM tasks WHERE project_id = ?1 AND status = 'delivering'
         UNION ALL
         SELECT c.id, t.parent_id, c.depth + 1 FROM chain c JOIN tasks t ON t.id = c.up)
     SELECT c.id FROM chain c JOIN tasks t ON t.id = c.id
      GROUP BY c.id, t.created_at
      ORDER BY MAX(c.depth) DESC, t.created_at, c.id";

/// The task's own stage (its `task_stages`) must be before `merged`.
const UNLINK_SQL: &str = concat!(
    "UPDATE tasks SET delivery_stage = NULL, version = version + 1, updated_at = ?1
      WHERE id = ?2 AND status NOT IN ('done', 'cancelled', 'delivering')
        AND NOT EXISTS (SELECT 1 FROM task_stages s
                         WHERE s.task_id = tasks.id
                           AND s.stage IN ('merged', 'released', 'deployed'))
        AND EXISTS (SELECT 1 FROM task_prs p WHERE p.task_id = tasks.id)
      RETURNING ",
    task_cols!()
);

/// The furthest stage the task's own PR reached (its `task_stages` rows).
async fn own_stage(
    conn: &mut SqliteConnection,
    task: TaskId,
) -> StoreResult<Option<DeliveryStage>> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT stage FROM task_stages WHERE task_id = ?")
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
async fn project_stages(
    conn: &mut SqliteConnection,
    project: ProjectId,
) -> StoreResult<Vec<DeliveryStage>> {
    let stages: Option<String> =
        sqlx::query_scalar("SELECT stages FROM project_delivery WHERE project_id = ?")
            .bind(project.to_string())
            .fetch_optional(&mut *conn)
            .await?;
    stages.map_or(Ok(Vec::new()), |s| stages_from_json(&s))
}

/// What the parent rule needs of each child of `parent`.
async fn child_states(conn: &mut SqliteConnection, parent: TaskId) -> StoreResult<Vec<ChildState>> {
    sqlx::query("SELECT status, delivery_stage FROM tasks WHERE parent_id = ?")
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
         review_state, review_comment_cursor, review_cursor"
    };
}

fn pr_from(row: &SqliteRow) -> StoreResult<TaskPr> {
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
    })
}

async fn pr_of(conn: &mut SqliteConnection, task: TaskId) -> StoreResult<Option<TaskPr>> {
    sqlx::query(concat!(
        "SELECT ",
        pr_cols!(),
        " FROM task_prs WHERE task_id = ?"
    ))
    .bind(task.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(pr_from)
    .transpose()
}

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
async fn insert_pr(conn: &mut SqliteConnection, task: &Task, pr: &NewTaskPr) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(task.id.to_string())
    .bind(task.project_id.to_string())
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
    conn: &mut SqliteConnection,
    task: TaskId,
    stage: DeliveryStage,
    at: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO task_stages (task_id, stage, reached_at) VALUES (?, ?, ?)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
    .bind(task.to_string())
    .bind(stage.as_str())
    .bind(ts::enc(at))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn task_locked(conn: &mut SqliteConnection, id: TaskId) -> StoreResult<Option<Task>> {
    sqlx::query(concat!("SELECT ", task_cols!(), " FROM tasks WHERE id = ?"))
        .bind(id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(task_from)
        .transpose()
}

/// `link_pr` inside its write transaction; the caller commits only `Linked` / `Relinked`.
async fn link_locked(conn: &mut SqliteConnection, req: &LinkPrRequest) -> StoreResult<LinkOutcome> {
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
        sqlx::query("DELETE FROM task_prs WHERE task_id = ?")
            .bind(task.id.to_string())
            .execute(&mut *conn)
            .await?;
    }
    if !insert_pr(conn, &task, &req.pr).await? {
        return Err(StoreError::Corrupt(format!("PR {} conflicts", req.pr.url)));
    }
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
    insert_stage(conn, task.id, DeliveryStage::InPr, req.now).await?;
    let event = pr_linked_event(task.id, &req.pr.url, existing.as_ref(), req.actor, req.now);
    record_event(conn, &updated, &event, req.token).await?;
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
    m: &StageMove,
    stage: DeliveryStage,
) -> StoreResult<()> {
    let implied = stage != m.to;
    sqlx::query(
        "INSERT INTO task_stages (task_id, stage, reached_at, implied, signal_id, detail)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (task_id, stage) DO NOTHING",
    )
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

/// The `WHERE` shared by `list_tasks` and `count_tasks` (everything but the `after` cursor).
/// `?5` is top_level, `?6` the done mode (`any`/`unseen`/`auto`), `?7` its `since`, `?8` the
/// title LIKE pattern (backslash escapes).
macro_rules! task_where {
    () => {
        "(?1 IS NULL OR project_id = ?1
                    OR EXISTS (SELECT 1 FROM task_projects tp
                               WHERE tp.task_id = tasks.id AND tp.project_id = ?1))
               AND (?2 IS NULL OR status = ?2)
               AND (?3 IS NULL OR owner_agent_id = ?3)
               AND (?4 IS NULL OR parent_id = ?4)
               AND (?5 = 0 OR parent_id IS NULL)
               AND (status <> 'done' OR ?6 = 'any'
                    OR (acked_at IS NULL
                        AND ((?6 = 'unseen' AND done_at >= ?7)
                             OR (?6 = 'auto' AND done_at < ?7))))
               AND (?8 IS NULL OR title LIKE ?8 ESCAPE '\\')"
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
                          WHERE w.task_id = t.id AND w.explicit = 1
                            AND w.pin_session = t.owner_session_id))"
    };
}

/// The statement `list_tasks` runs for `filter`. A literal `status = 'done'` lets the planner
/// use the partial index `tasks_done`; `TaskOrder::DoneNewest` is only meaningful for done
/// rows, so it always carries the literal. Public (hidden) so a test can `EXPLAIN` it.
#[doc(hidden)]
pub fn list_tasks_sql(filter: &TaskFilter) -> &'static str {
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
    macro_rules! created {
        () => {
            " AND (?9 IS NULL
                    OR (created_at, id) > (SELECT created_at, id FROM tasks WHERE id = ?9))
                 ORDER BY created_at, id
                 LIMIT ?10"
        };
    }
    match (filter.order, filter.status == Some(TaskStatus::Done)) {
        (TaskOrder::Created, false) => list_sql!("", created!()),
        (TaskOrder::Created, true) => list_sql!("status = 'done' AND ", created!()),
        (TaskOrder::DoneNewest, _) => list_sql!(
            "status = 'done' AND ",
            " AND (?9 IS NULL
                    OR (done_at, id) < (SELECT done_at, id FROM tasks WHERE id = ?9))
                 ORDER BY done_at DESC, id DESC
                 LIMIT ?10"
        ),
    }
}

/// The statement `count_tasks` runs for `filter` (same `status = 'done'` literal rule).
#[doc(hidden)]
pub fn count_tasks_sql(filter: &TaskFilter) -> &'static str {
    if filter.status == Some(TaskStatus::Done) {
        concat!(
            "SELECT COUNT(*) FROM tasks WHERE status = 'done' AND ",
            task_where!()
        )
    } else {
        concat!("SELECT COUNT(*) FROM tasks WHERE ", task_where!())
    }
}

/// `store::eligible` as SQL over the `tasks` row in scope, for picking a candidate in
/// `claim_next_task` (the claim itself decides with `store::eligible`). Binds, in order:
/// harness, host, home project, home project.
macro_rules! eligible {
    () => {
        "COALESCE((eligible_harness IS NULL OR eligible_harness = ?)
                  AND (eligible_host IS NULL OR eligible_host = ?)
                  AND (project_id = ? OR EXISTS (SELECT 1 FROM task_projects tp
                                                 WHERE tp.task_id = tasks.id
                                                   AND tp.project_id = ?)), 0)"
    };
}

/// The guarded claim on an already-open write transaction.
async fn claim_locked(
    conn: &mut SqliteConnection,
    task: TaskId,
    req: &ClaimRequest,
) -> StoreResult<ClaimAttempt> {
    let c = &req.claimant;
    let id = task.to_string();
    let agent = c.agent.to_string();
    let now = ts::enc(req.now);

    let Some(row) = sqlx::query(concat!("SELECT ", task_cols!(), " FROM tasks WHERE id = ?"))
        .bind(&id)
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
    let extra: Vec<ProjectId> =
        sqlx::query_scalar::<_, String>("SELECT project_id FROM task_projects WHERE task_id = ?")
            .bind(&id)
            .fetch_all(&mut *conn)
            .await?
            .iter()
            .map(|p| uuid_of(p))
            .collect::<StoreResult<_>>()?;
    if !eligible(&previous, &extra, c) {
        return Ok(ClaimAttempt {
            previous: Some(previous),
            eligible: false,
            claimed: None,
        });
    }

    // A `requires_plan` task is claimed into `planning`; a planning task stays planning on a
    // takeover, and a submitted plan (waiting on the human) keeps having no lease.
    let claimed = sqlx::query(concat!(
        "UPDATE tasks
            SET owner_session_id = ?, owner_agent_id = ?,
                status = CASE WHEN status = 'open' AND requires_plan THEN 'planning'
                              WHEN status = 'planning' THEN 'planning'
                              ELSE 'claimed' END,
                plan_state = CASE WHEN status = 'open' AND requires_plan THEN 'drafting'
                                  ELSE plan_state END,
                lease_expires_at = CASE WHEN status = 'planning' AND plan_state = 'submitted'
                                        THEN NULL ELSE ? END,
                lease_epoch = lease_epoch + 1, version = version + 1, updated_at = ?, ",
        clear_block!(),
        "
          WHERE id = ?
            AND (status = 'open'
                 OR (status IN ('claimed', 'planning') AND lease_expires_at < ?)
                 OR (status IN ('claimed', 'planning', 'blocked', 'review') AND owner_agent_id = ?
                     AND (owner_session_id = ?
                          OR NOT EXISTS (SELECT 1 FROM sessions s
                                          WHERE s.id = tasks.owner_session_id
                                            AND s.last_heartbeat_at >= ?))))
          RETURNING ",
        task_cols!()
    ))
    .bind(c.session.to_string())
    .bind(&agent)
    .bind(ts::enc(req.lease_until(&previous)))
    .bind(&now)
    .bind(&id)
    .bind(&now)
    .bind(&agent)
    .bind(c.session.to_string())
    .bind(ts::enc(req.live_since))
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

/// The task `id` as read inside a transaction.
async fn task_in(conn: &mut SqliteConnection, id: TaskId) -> StoreResult<Task> {
    let row = sqlx::query(concat!("SELECT ", task_cols!(), " FROM tasks WHERE id = ?"))
        .bind(id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    task_from(&row)
}

/// Message columns (alias `m`) as a literal, so queries stay static SQL.
macro_rules! message_cols {
    () => {
        "m.id, m.project_id, m.from_agent_id, m.from_session_id, m.to_kind, m.to_id, m.task_id,
         m.subject, m.body, m.importance, m.reply_to, m.created_at, m.kind, m.options"
    };
}

/// Recipient rows (alias-free, so usable in `UPDATE`) belonging to `?1` agent / `?2` session:
/// the agent's own rows, or the session's. For the human both are NULL, which matches only
/// the human's rows.
macro_rules! owned_rows {
    () => {
        "((recipient_session_id IS NULL
           AND (recipient_agent_id IS ?1
                OR recipient_agent_id IN (SELECT f.id FROM agents f WHERE f.merged_into = ?1)))
          OR (recipient_agent_id IS NULL AND recipient_session_id = ?2))"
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
            " AND (r.recipient_session_id IS NOT NULL OR m.from_agent_id IS NOT r.recipient_agent_id)
              AND NOT (r.recipient_session_id IS NULL AND EXISTS (
                  SELECT 1 FROM message_recipients r2
                   WHERE r2.message_id = r.message_id AND r2.acked_at IS NULL
                     AND r2.recipient_session_id IS NULL
                     AND r2.recipient_agent_id IS NOT r.recipient_agent_id
                     AND (r2.recipient_agent_id = ?1
                          OR (r.recipient_agent_id IS NOT ?1
                              AND r2.recipient_agent_id < r.recipient_agent_id
                              AND r2.recipient_agent_id IN
                                  (SELECT f.id FROM agents f WHERE f.merged_into = ?1)))))"
        )
    };
}

/// Project / task messages (alias `m`) due to `?1` (agent, or NULL for the human) that it has
/// no row for yet: broadcasts to its home project after its cursor, and posts in threads of
/// tasks it owns or created. Never its own mail. A row of an agent folded into `?1` counts as
/// its row: a fold moves task ownership and creation to the survivor, and a post the folded
/// agent already acked must not come back unread. A delivery that was separately due to the
/// survivor is not hidden: the merge gives it its own row before the fold.
macro_rules! pending_messages {
    () => {
        "m.from_agent_id IS NOT ?1
         AND ((m.to_kind = 'project'
               AND EXISTS (SELECT 1 FROM agent_cursors c
                           WHERE c.agent_id = ?1 AND c.project_id = m.to_id
                             AND m.seq > c.acked_seq))
              OR (m.to_kind = 'task'
                  AND EXISTS (SELECT 1 FROM tasks t
                              WHERE t.id = m.task_id
                                AND (t.owner_agent_id = ?1 OR t.created_by_agent_id IS ?1))))
         AND NOT EXISTS (SELECT 1 FROM message_recipients r
                         WHERE r.message_id = m.id AND r.recipient_session_id IS NULL
                           AND (r.recipient_agent_id IS ?1
                                OR r.recipient_agent_id IN
                                   (SELECT f.id FROM agents f WHERE f.merged_into = ?1)))"
    };
}

fn message_from(row: &SqliteRow) -> StoreResult<Message> {
    let kind = parse_text(row.try_get("kind")?)?;
    let to_id: Option<uuid::Uuid> = opt_uuid(row, "to_id")?;
    let created_at = ts::dec(row.try_get("created_at")?)?;
    Ok(Message {
        id: uuid_of(row.try_get("id")?)?,
        project_id: opt_uuid(row, "project_id")?,
        from: Actor::from_ids(
            opt_uuid(row, "from_agent_id")?,
            opt_uuid(row, "from_session_id")?,
        ),
        to: Address::from_columns(row.try_get("to_kind")?, to_id).map_err(StoreError::Corrupt)?,
        subject: row.try_get("subject")?,
        body: row.try_get("body")?,
        importance: parse_text(row.try_get("importance")?)?,
        task_id: opt_uuid(row, "task_id")?,
        reply_to: opt_uuid(row, "reply_to")?,
        created_at,
        kind,
        options: options_from(row.try_get("options")?)?,
    })
}

async fn insert_message(
    conn: &mut SqliteConnection,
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
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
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
            "INSERT INTO message_recipients (message_id, recipient_agent_id, recipient_session_id)
             VALUES (?, ?, ?)",
        )
        .bind(m.id.to_string())
        .bind(agent.map(|a| a.to_string()))
        .bind(session.map(|s| s.to_string()))
        .execute(&mut *conn)
        .await?;
    }
    Ok(live)
}

/// `(agent, session)` bind values of a recipient.
fn recipient_binds(to: Recipient) -> (Option<String>, Option<String>) {
    let (agent, session) = to.ids();
    (agent.map(|a| a.to_string()), session.map(|s| s.to_string()))
}

/// Gives the recipient a row for every project / task message now due to it.
async fn materialize(conn: &mut SqliteConnection, to: Recipient) -> StoreResult<()> {
    let (agent, _) = recipient_binds(to);
    materialize_for(conn, agent.as_deref()).await
}

/// `materialize` for the agent `agent` (id text).
async fn materialize_agent(conn: &mut SqliteConnection, agent: &str) -> StoreResult<()> {
    materialize_for(conn, Some(agent)).await
}

async fn materialize_for(conn: &mut SqliteConnection, agent: Option<&str>) -> StoreResult<()> {
    sqlx::query(concat!(
        "INSERT INTO message_recipients (message_id, recipient_agent_id)
         SELECT m.id, ?1 FROM messages m WHERE ",
        pending_messages!(),
        " ON CONFLICT DO NOTHING"
    ))
    .bind(agent)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Runs a per-id `UPDATE` (binds `?1` agent, `?2` session, `?3` now, `?4` message id) on the
/// recipient's rows after materialising them; returns the rows changed.
async fn update_owned(
    pool: &SqlitePool,
    to: Recipient,
    ids: &[MessageId],
    now: OffsetDateTime,
    sql: &'static str,
) -> StoreResult<u64> {
    let (agent, session) = recipient_binds(to);
    let now = ts::enc(now);
    let mut tx = pool.begin_with(BEGIN_WRITE).await?;
    materialize(&mut tx, to).await?;
    let mut changed = 0;
    for id in ids {
        changed += sqlx::query(sql)
            .bind(&agent)
            .bind(&session)
            .bind(&now)
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    tx.commit().await?;
    Ok(changed)
}

/// Whether `task` may wait on `target` (see `BlockWrite`): the target exists and is not
/// closed, is neither the task nor one of its ancestors, and the chain of tasks the target
/// waits on never reaches `task`.
async fn wait_allowed(
    conn: &mut SqliteConnection,
    task: TaskId,
    target: TaskId,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM tasks WHERE id = ?1
                                              AND status NOT IN ('done', 'cancelled'))
            AND ?1 <> ?2
            AND ?1 NOT IN (WITH RECURSIVE anc(id) AS (
                               SELECT parent_id FROM tasks WHERE id = ?2 AND parent_id IS NOT NULL
                               UNION
                               SELECT t.parent_id FROM tasks t JOIN anc ON t.id = anc.id
                                WHERE t.parent_id IS NOT NULL)
                           SELECT id FROM anc)
            AND ?2 NOT IN (WITH RECURSIVE chain(id) AS (
                               SELECT ?1
                               UNION
                               SELECT t.waiting_task_id FROM tasks t JOIN chain ON t.id = chain.id
                                WHERE t.status = 'blocked' AND t.waiting_kind = 'task'
                                  AND t.waiting_task_id IS NOT NULL)
                           SELECT id FROM chain)",
    )
    .bind(target.to_string())
    .bind(task.to_string())
    .fetch_one(&mut *conn)
    .await?)
}

/// `done` just became done: applies `rule` to every blocked task waiting on it.
async fn unblock_waiting(
    conn: &mut SqliteConnection,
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
         WHERE status = 'blocked' AND waiting_kind = 'task' AND waiting_task_id = ?
         ORDER BY created_at, id"
    ))
    .bind(done.id.to_string())
    .fetch_all(&mut *conn)
    .await?
    .iter()
    .map(task_from)
    .collect::<StoreResult<_>>()?;
    let at = ts::enc(now);
    let mut out = Vec::with_capacity(waiting.len());
    for dep in waiting {
        let live: bool = match dep.owner_session_id {
            Some(s) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM sessions
                                     WHERE id = ? AND last_heartbeat_at >= ?)",
                )
                .bind(s.to_string())
                .bind(ts::enc(rule.live_since))
                .fetch_one(&mut *conn)
                .await?
            }
            None => false,
        };
        let row = if live {
            sqlx::query(concat!(
                "UPDATE tasks SET status = 'claimed', lease_expires_at = ?, ",
                clear_block!(),
                ", version = version + 1, updated_at = ?
                 WHERE id = ? AND status = 'blocked' RETURNING ",
                task_cols!()
            ))
            .bind(ts::enc(now + dep.lease_ttl.unwrap_or(rule.default_ttl)))
            .bind(&at)
            .bind(dep.id.to_string())
            .fetch_optional(&mut *conn)
            .await?
        } else {
            sqlx::query(concat!(
                "UPDATE tasks SET status = 'open', owner_session_id = NULL, owner_agent_id = NULL,
                        lease_expires_at = NULL, plan_state = 'none', ",
                clear_block!(),
                ", version = version + 1, updated_at = ?
                 WHERE id = ? AND status = 'blocked' RETURNING ",
                task_cols!()
            ))
            .bind(&at)
            .bind(dep.id.to_string())
            .fetch_optional(&mut *conn)
            .await?
        };
        let Some(row) = row else { continue };
        let task = task_from(&row)?;
        let (event, note) = unblocked_records(&task, done, !live, actor, now);
        record_event(conn, &task, &event, token).await?;
        insert_message(conn, &note, token).await?;
        out.push(Unblocked { task, note });
    }
    Ok(out)
}

/// Applies `rule` (when given) to the waiting tasks of each task in `tasks` that is `done`:
/// the tasks one write made `done` (the task itself, the `delivering` parents it finished).
async fn unblock_done(
    conn: &mut SqliteConnection,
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

/// An FTS5 query matching every whitespace-separated word of `query` as a literal phrase, so
/// FTS syntax characters in the input are never parsed as operators.
fn fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Session columns (alias `s`) as a literal, so queries stay static SQL.
macro_rules! session_cols {
    () => {
        "s.id, s.agent_id, s.token_id, s.started_at, s.last_heartbeat_at, s.last_tool_call_at,
         s.turn_state, s.turn_state_at, s.wake_channel, s.wake_task_id, s.wake_until,
         s.last_woken_at, s.run_id"
    };
}

fn token_from(row: &SqliteRow) -> StoreResult<TokenInfo> {
    let last_used: Option<&str> = row.try_get("last_used_at")?;
    let revoked: Option<&str> = row.try_get("revoked_at")?;
    Ok(TokenInfo {
        id: uuid_of(row.try_get("id")?)?,
        label: row.try_get("label")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        last_used_at: last_used.map(ts::dec).transpose()?,
        revoked_at: revoked.map(ts::dec).transpose()?,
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
/// caller's write transaction. Only when it returns a row is the token inserted and linked
/// (the label comes from that row), so a lost race creates nothing.
async fn consume_row(
    tx: &mut SqliteConnection,
    kind: &str,
    from_status: &str,
    secret_hash: &str,
    host: Option<&str>,
    now: OffsetDateTime,
    token: &NewToken<'_>,
) -> StoreResult<Option<Enrollment>> {
    let now = ts::enc(now);
    let Some(row) = sqlx::query(concat!(
        "UPDATE enrollments SET status = 'consumed', host = COALESCE(?, host)
         WHERE secret_hash = ? AND kind = ? AND status = ? AND expires_at > ?
         RETURNING ",
        enrollment_cols!()
    ))
    .bind(host)
    .bind(secret_hash)
    .bind(kind)
    .bind(from_status)
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let mut e = enrollment_from(&row)?;
    sqlx::query("INSERT INTO tokens (id, label, hash, created_at) VALUES (?, ?, ?, ?)")
        .bind(token.id.to_string())
        .bind(enrollment_token_label(&e))
        .bind(token.hash)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE enrollments SET token_id = ? WHERE id = ?")
        .bind(token.id.to_string())
        .bind(e.id.to_string())
        .execute(&mut *tx)
        .await?;
    e.token_id = Some(token.id);
    Ok(Some(e))
}

fn enrollment_from(row: &SqliteRow) -> StoreResult<Enrollment> {
    let approved: Option<&str> = row.try_get("approved_at")?;
    Ok(Enrollment {
        id: uuid_of(row.try_get("id")?)?,
        kind: parse_text(row.try_get("kind")?)?,
        label: row.try_get("label")?,
        host: row.try_get("host")?,
        status: parse_text(row.try_get("status")?)?,
        token_id: opt_uuid(row, "token_id")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        expires_at: ts::dec(row.try_get("expires_at")?)?,
        approved_at: approved.map(ts::dec).transpose()?,
        requester_ip: row.try_get("requester_ip")?,
    })
}

/// The guarded state change behind `Store::transition_task`, inside the caller's
/// transaction (which commits it, also when the guard did not match).
async fn transition_in(
    conn: &mut SqliteConnection,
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
    if let Some(target) = waiting.and_then(|w| w.task())
        && !wait_allowed(conn, req.task, target).await?
    {
        return Ok(None);
    }
    // The values an update replaces, read under the write lock.
    let mut event = req.event.clone();
    if block.record_previous {
        let previous = sqlx::query(concat!("SELECT ", task_cols!(), " FROM tasks WHERE id = ?"))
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
            SET status = COALESCE(?, status),
                plan_state = COALESCE(?, plan_state),
                sanctioned = COALESCE(?, sanctioned),
                lease_expires_at = CASE WHEN ? THEN lease_expires_at ELSE ? END,
                owner_session_id = CASE WHEN ? THEN NULL ELSE owner_session_id END,
                owner_agent_id = CASE WHEN ? THEN NULL ELSE owner_agent_id END,
                done_at = CASE WHEN COALESCE(?, status) = 'done' AND status <> 'done' THEN ?
                               WHEN COALESCE(?, status) = 'done' THEN done_at
                               ELSE NULL END,
                acked_at = CASE WHEN COALESCE(?, status) = 'done' THEN acked_at
                                ELSE NULL END,
                block_reason = CASE WHEN COALESCE(?, status) <> 'blocked' THEN NULL
                                    ELSE COALESCE(?, block_reason) END,
                blocked_at = CASE WHEN COALESCE(?, status) <> 'blocked' THEN NULL
                                  WHEN status <> 'blocked' THEN ?
                                  ELSE blocked_at END,
                waiting_kind = CASE WHEN COALESCE(?, status) <> 'blocked' THEN NULL
                                    WHEN ? THEN ? ELSE waiting_kind END,
                waiting_task_id = CASE WHEN COALESCE(?, status) <> 'blocked' THEN NULL
                                       WHEN ? THEN ? ELSE waiting_task_id END,
                waiting_text = CASE WHEN COALESCE(?, status) <> 'blocked' THEN NULL
                                    WHEN ? THEN ? ELSE waiting_text END,
                unblock_text = CASE WHEN COALESCE(?, status) <> 'blocked' THEN NULL
                                    ELSE COALESCE(?, unblock_text) END,
                delivery_stage = COALESCE(?, delivery_stage),
                version = version + 1, updated_at = ?
          WHERE id = ?
            AND instr(?, ',' || status || ',') > 0
            AND (? IS NULL OR instr(?, ',' || plan_state || ',') > 0)
            AND (? IS NULL OR owner_session_id = ?)
            AND (? IS NULL
                 OR ? = (SELECT p.id FROM messages p
                          WHERE p.task_id = tasks.id AND p.kind = 'plan'
                          ORDER BY p.seq DESC LIMIT 1))
            AND (? IS NULL OR version = ?)
          RETURNING ",
        task_cols!()
    ))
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
                SET acked_at = ?1, delivered_at = COALESCE(delivered_at, ?1)
              WHERE recipient_agent_id IS NULL AND recipient_session_id IS NULL
                AND acked_at IS NULL
                AND message_id IN (SELECT id FROM messages
                                    WHERE task_id = ?2 AND kind = 'plan')",
        )
        .bind(ts::enc(req.now))
        .bind(req.task.to_string())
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
impl Store for SqliteStore {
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
        sqlx::query("INSERT INTO tokens (id, label, hash, created_at) VALUES (?, ?, ?, ?)")
            .bind(id.to_string())
            .bind(label)
            .bind(hash)
            .bind(ts::enc(now))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn use_token(&self, hash: &str, now: OffsetDateTime) -> StoreResult<Option<TokenId>> {
        let id: Option<String> = sqlx::query_scalar(
            "UPDATE tokens SET last_used_at = ? WHERE hash = ? AND revoked_at IS NULL
             RETURNING id",
        )
        .bind(ts::enc(now))
        .bind(hash)
        .fetch_optional(&self.pool)
        .await?;
        id.as_deref().map(uuid_of).transpose()
    }

    async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        let found: Option<String> = sqlx::query_scalar(
            "UPDATE tokens SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ? RETURNING id",
        )
        .bind(ts::enc(now))
        .bind(id.to_string())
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
        let now = ts::enc(e.now);
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        sqlx::query(
            "UPDATE enrollments SET status = 'expired'
             WHERE status IN ('pending', 'approved') AND expires_at <= ?",
        )
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM enrollments WHERE expires_at < ?")
            .bind(ts::enc(e.now - TimeDuration::days(1)))
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO enrollments (id, kind, secret_hash, user_code_hash, label, host, status,
                                      created_at, expires_at, requester_ip)
             VALUES (?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?)",
        )
        .bind(e.id.to_string())
        .bind(e.kind.as_str())
        .bind(e.secret_hash)
        .bind(e.user_code_hash)
        .bind(e.label)
        .bind(e.host)
        .bind(&now)
        .bind(ts::enc(e.expires_at))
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
             WHERE user_code_hash = ? AND kind = 'device' AND status = 'pending'
               AND expires_at > ?"
        ))
        .bind(user_code_hash)
        .bind(ts::enc(now))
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
        let now = ts::enc(now);
        let (status, approved_at) = if approve {
            ("approved", Some(now.clone()))
        } else {
            ("denied", None)
        };
        sqlx::query(concat!(
            "UPDATE enrollments SET status = ?, approved_at = ?
             WHERE id = ? AND kind = 'device' AND status = 'pending' AND expires_at > ?
             RETURNING ",
            enrollment_cols!()
        ))
        .bind(status)
        .bind(approved_at)
        .bind(id.to_string())
        .bind(&now)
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        if let Some(e) =
            consume_row(&mut tx, "device", "approved", secret_hash, None, now, token).await?
        {
            tx.commit().await?;
            return Ok(PollOutcome::Consumed(e));
        }
        let row = sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments WHERE secret_hash = ? AND kind = 'device'"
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
        let found: Option<String> = sqlx::query_scalar(
            "UPDATE enrollments SET status = 'denied'
             WHERE id = ? AND status = 'pending' AND expires_at > ?
             RETURNING id",
        )
        .bind(id.to_string())
        .bind(ts::enc(now))
        .fetch_optional(&self.pool)
        .await?;
        Ok(found.is_some())
    }

    async fn list_pending_enrollments(&self, now: OffsetDateTime) -> StoreResult<Vec<Enrollment>> {
        sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments
             WHERE status = 'pending' AND expires_at > ?
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(ts::enc(now))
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
        let now = ts::enc(now);
        sqlx::query(
            "INSERT INTO outbox (kind, project_id, payload, created_at, published_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(kind)
        .bind(project.map(|p| p.to_string()))
        .bind(payload.to_string())
        .bind(&now)
        .bind(&now)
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
            "INSERT INTO projects (id, key, display_name, created_at) VALUES (?, ?, ?, ?)
             ON CONFLICT (key) DO NOTHING",
        )
        .bind(ProjectId::new().to_string())
        .bind(key)
        .bind(display_name)
        .bind(ts::enc(now))
        .execute(&self.pool)
        .await?;
        self.get_project_by_key(key)
            .await?
            .ok_or(StoreError::NotFound("project"))
    }

    async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        // A live key first; else an adopted local key resolves to where it moved.
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE id = COALESCE(
                 (SELECT id FROM projects WHERE key = ?1 AND merged_into IS NULL),
                 (SELECT project_id FROM project_aliases WHERE key = ?1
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
             WHERE id = COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)"
        ))
        .bind(id.to_string())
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
        let adopted: Option<String> = sqlx::query_scalar(
            "SELECT project_id FROM project_aliases WHERE local_host = ? AND local_folder = ?
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(host)
        .bind(folder)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(id) = adopted {
            return self
                .get_project(uuid_of(&id)?)
                .await?
                .ok_or(StoreError::NotFound("project"));
        }
        // The plain key first; if another project has it, the folder-suffixed one. Either
        // insert may lose a race to the same folder, which the lookup below then finds.
        for candidate in [key.to_string(), super::suffixed_local_key(key, folder)] {
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at, local_host, local_folder)
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(ProjectId::new().to_string())
            .bind(&candidate)
            .bind(display_name)
            .bind(ts::enc(now))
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
             WHERE local_host = ? AND local_folder = ? AND merged_into IS NULL"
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
            "UPDATE projects SET adopt_key = ?1
             WHERE id = ?2 AND local_folder IS NOT NULL AND key <> ?1
               AND adopt_key IS NOT ?1",
        )
        .bind(key)
        .bind(id.to_string())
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
        let src = id.to_string();
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let row = sqlx::query(
            "SELECT key, local_host, local_folder, adopt_key FROM projects
             WHERE id = ? AND merged_into IS NULL AND local_folder IS NOT NULL
               AND adopt_key IS NOT NULL",
        )
        .bind(&src)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("project"))?;
        let old_key: String = row.try_get("key")?;
        let host: String = row.try_get("local_host")?;
        let folder: String = row.try_get("local_folder")?;
        let new_key: String = row.try_get("adopt_key")?;
        let target: Option<String> = sqlx::query_scalar(
            "SELECT id FROM projects WHERE key = ? AND merged_into IS NULL AND id <> ?",
        )
        .bind(&new_key)
        .bind(&src)
        .fetch_optional(&mut *tx)
        .await?;
        let dst = target.clone().unwrap_or_else(|| src.clone());
        sqlx::query(
            "INSERT INTO project_aliases (id, key, project_id, local_host, local_folder, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(ProjectId::new().to_string())
        .bind(&old_key)
        .bind(&dst)
        .bind(&host)
        .bind(&folder)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        let Some(dst) = target else {
            sqlx::query(
                "UPDATE projects SET key = ?, display_name = ?, local_host = NULL,
                        local_folder = NULL, adopt_key = NULL
                 WHERE id = ?",
            )
            .bind(&new_key)
            .bind(display_name)
            .bind(&src)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            let p = self
                .get_project(id)
                .await?
                .ok_or(StoreError::NotFound("project"))?;
            return Ok(Adoption::Renamed(p));
        };
        merge_project(&mut tx, &src, &dst, now).await?;
        tx.commit().await?;
        let p = self
            .get_project(uuid_of(&dst)?)
            .await?
            .ok_or(StoreError::NotFound("project"))?;
        Ok(Adoption::Merged(p))
    }

    async fn rename_project(&self, id: ProjectId, display_name: &str) -> StoreResult<()> {
        let done = sqlx::query("UPDATE projects SET display_name = ? WHERE id = ?")
            .bind(display_name)
            .bind(id.to_string())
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
             WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)"
        ))
        .bind(project.to_string())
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // A project folded by a merge stores its settings on the project it moved into.
        let d = &ProjectDelivery {
            project_id: live_project(&mut tx, d.project_id).await?,
            ..d.clone()
        };
        upsert_delivery(&mut tx, d).await?;

        // Children before parents (the same order as the Postgres store, which locks in it).
        let delivering: Vec<String> = sqlx::query_scalar(DELIVERING_LEAF_FIRST_SQL)
            .bind(d.project_id.to_string())
            .fetch_all(&mut *tx)
            .await?;
        let (mut moved, mut finished) = (Vec::new(), Vec::new());
        for id in &delivering {
            let id: TaskId = uuid_of(id)?;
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
                    SET status = 'done', done_at = ?1, version = version + 1, updated_at = ?1
                  WHERE id = ?2 AND status = 'delivering'
                  RETURNING ",
                task_cols!()
            ))
            .bind(ts::enc(d.updated_at))
            .bind(state.task.to_string())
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let Some(previous) = pr_of(&mut tx, task).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let updated = sqlx::query(UNLINK_SQL)
            .bind(ts::enc(now))
            .bind(task.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(task_from)
            .transpose()?;
        let Some(updated) = updated else {
            tx.rollback().await?;
            return Ok(None);
        };
        sqlx::query("DELETE FROM task_prs WHERE task_id = ?")
            .bind(task.to_string())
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
        let listed =
            serde_json::to_string(&tasks.iter().map(|i| i.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE task_id IN (SELECT value FROM json_each(?)) ORDER BY task_id"
        ))
        .bind(listed)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(pr_from)
        .collect()
    }

    async fn task_stages(&self, task: TaskId) -> StoreResult<Vec<TaskStageRow>> {
        let mut rows = sqlx::query(
            "SELECT task_id, stage, reached_at, implied, signal_id, detail
               FROM task_stages WHERE task_id = ?",
        )
        .bind(task.to_string())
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
        let done = sqlx::query(
            "INSERT INTO delivery_signals
                 (id, project_id, kind, source, version, sha, environment, url, delivery_id,
                  outcome, matched, received_at)
             VALUES (?1, COALESCE((SELECT merged_into FROM projects WHERE id = ?2), ?2), ?3, ?4,
                     ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT (project_id, delivery_id) WHERE delivery_id IS NOT NULL DO NOTHING",
        )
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
        .execute(&self.pool)
        .await?;
        Ok(if done.rows_affected() == 1 {
            SignalInsert::Inserted
        } else {
            SignalInsert::Duplicate
        })
    }

    async fn get_etag(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT etag FROM github_cache WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    async fn put_etag(&self, key: &str, etag: &str, now: OffsetDateTime) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO github_cache (key, etag, fetched_at) VALUES (?, ?, ?)
             ON CONFLICT (key) DO UPDATE SET etag = excluded.etag,
                                             fetched_at = excluded.fetched_at",
        )
        .bind(key)
        .bind(etag)
        .bind(ts::enc(now))
        .execute(&self.pool)
        .await?;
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
                AND d.stages <> '[]' AND d.github_enabled = 1 AND d.repo IS NOT NULL",
        )
        .fetch_all(&mut *conn)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let id: TaskId = uuid_of(row.try_get("id")?)?;
            let waiting: Option<&str> = row.try_get("waiting_since")?;
            let (Some(task), Some(pr)) = (
                task_locked(&mut conn, id).await?,
                pr_of(&mut conn, id).await?,
            ) else {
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
            let waiting_since = waiting.map(ts::dec).transpose()?.unwrap_or(task.updated_at);
            out.push(InFlight {
                task,
                pr,
                delivery,
                waiting_since,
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
                            WHERE d.project_id = tasks.project_id AND d.stages <> '[]'
                              AND d.github_enabled = 1 AND d.repo = ?)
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let previous = sqlx::query(concat!(
            "SELECT ",
            pr_cols!(),
            " FROM task_prs WHERE repo = ? AND number = ?"
        ))
        .bind(&s.repo)
        .bind(s.number)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(pr_from)
        .transpose()?;
        let Some(previous) = previous else {
            tx.rollback().await?;
            return Ok(None);
        };
        sqlx::query(
            "UPDATE task_prs
                SET ci_state = CASE WHEN head_sha IS ?2 THEN ci_state ELSE 'none' END,
                    ci_failing = CASE WHEN head_sha IS ?2 THEN ci_failing ELSE '[]' END,
                    head_ref = ?1, head_sha = ?2, base_ref = ?3, title = ?4, state = ?5,
                    merged_at = ?6, merge_commit_sha = ?7, mergeable = COALESCE(?8, mergeable),
                    checked_at = ?9
              WHERE task_id = ?10",
        )
        .bind(&s.head_ref)
        .bind(&s.head_sha)
        .bind(&s.base_ref)
        .bind(cap_chars(&s.title, PR_TITLE_MAX))
        .bind(s.state.as_str())
        .bind(s.merged_at.map(ts::enc))
        .bind(&s.merge_commit_sha)
        .bind(&s.mergeable)
        .bind(ts::enc(now))
        .bind(previous.task_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(previous))
    }

    async fn set_ci(&self, w: &CiWrite) -> StoreResult<Option<CiWritten>> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
            "UPDATE task_prs SET ci_state = ?, ci_failing = ?, checked_at = ? WHERE task_id = ?",
        )
        .bind(w.state.as_str())
        .bind(serde_json::to_string(&w.failing).expect("strings serialize"))
        .bind(ts::enc(w.now))
        .bind(w.task.to_string())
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
                      WHERE task_id = ? AND kind = 'ci_changed'
                        AND json_extract(payload, '$.state') = 'failing'
                        AND json_extract(payload, '$.head_sha') = ?",
                )
                .bind(w.task.to_string())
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        if task_locked(&mut tx, w.task).await?.is_none() {
            tx.rollback().await?;
            return Ok(false);
        }
        let done = sqlx::query(
            "UPDATE task_prs
                SET review_state = ?,
                    review_comment_cursor = MAX(review_comment_cursor, ?),
                    review_cursor = MAX(review_cursor, ?)
              WHERE task_id = ? AND number = ?
                AND (review_state <> ? OR review_comment_cursor < ? OR review_cursor < ?)",
        )
        .bind(w.review_state.as_str())
        .bind(w.comment_cursor)
        .bind(w.review_cursor)
        .bind(w.task.to_string())
        .bind(w.number)
        .bind(w.review_state.as_str())
        .bind(w.comment_cursor)
        .bind(w.review_cursor)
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let current: Option<String> =
            sqlx::query_scalar("SELECT state FROM github_health WHERE scope = ?")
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
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (scope) DO UPDATE
                SET since = CASE WHEN github_health.state = excluded.state
                                 THEN github_health.since ELSE excluded.since END,
                    state = excluded.state,
                    until = excluded.until,
                    last_ok_at = COALESCE(excluded.last_ok_at, github_health.last_ok_at)",
        )
        .bind(scope)
        .bind(state.as_str())
        .bind(ts::enc(now))
        .bind(until.map(ts::enc))
        .bind(ok.then(|| ts::enc(now)))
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
            let opt = |col: &str| -> StoreResult<Option<OffsetDateTime>> {
                row.try_get::<Option<&str>, _>(col)?
                    .map(ts::dec)
                    .transpose()
            };
            Ok(GithubHealth {
                scope: row.try_get("scope")?,
                state: parse_text(row.try_get("state")?)?,
                since: ts::dec(row.try_get("since")?)?,
                until: opt("until")?,
                last_ok_at: opt("last_ok_at")?,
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
        let id = AgentId::new().to_string();
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // A home project retired by a merge resolves to the project it moved into.
        let project = match project {
            Some(p) => Some(live_project(&mut tx, p).await?.to_string()),
            None => None,
        };
        let inserted = sqlx::query(
            "INSERT INTO agents (id, project_id, host, harness, created_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(&id)
        .bind(&project)
        .bind(host)
        .bind(harness)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if inserted && project.is_some() {
            sqlx::query(
                "INSERT INTO agent_cursors (agent_id, project_id, acked_seq, updated_at)
                 VALUES (?, ?, (SELECT COALESCE(MAX(seq), 0) FROM messages), ?)",
            )
            .bind(&id)
            .bind(&project)
            .bind(ts::enc(now))
            .execute(&mut *tx)
            .await?;
        }
        let row = sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE project_id IS ? AND host = ? AND harness = ?",
        )
        .bind(&project)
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
             WHERE id = COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)",
        )
        .bind(id.to_string())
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
             ORDER BY created_at DESC, id DESC LIMIT ?",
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
        let now = ts::enc(now);
        // An agent folded away by a merge (between the caller's lookup and this insert)
        // never gets a new session: it goes to the agent it was folded into, in the insert.
        sqlx::query(
            "INSERT INTO sessions
                 (id, agent_id, token_id, started_at, last_heartbeat_at, last_tool_call_at)
             VALUES (?1, COALESCE((SELECT merged_into FROM agents WHERE id = ?2), ?2),
                     ?3, ?4, ?5, ?6)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(agent.to_string())
        .bind(token.to_string())
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        self.get_session(id)
            .await?
            .ok_or(StoreError::NotFound("session"))
    }

    async fn touch_heartbeat(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        let done = sqlx::query("UPDATE sessions SET last_heartbeat_at = ? WHERE id = ?")
            .bind(ts::enc(now))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    async fn touch_tool_call(&self, id: SessionId, now: OffsetDateTime) -> StoreResult<()> {
        let now = ts::enc(now);
        let done = sqlx::query(
            "UPDATE sessions SET last_tool_call_at = ?, last_heartbeat_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(id.to_string())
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
            " FROM sessions s WHERE s.id = ?"
        ))
        .bind(id.to_string())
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
             WHERE (? IS NULL OR a.project_id = ?) AND a.merged_into IS NULL
             ORDER BY s.started_at, s.id"
        );
        let project = project.map(|p| p.to_string());
        sqlx::query(sql)
            .bind(&project)
            .bind(&project)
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // Project, creator and chain ids resolve through merges here, under the write lock.
        let live = live_task(&mut tx, task).await?;
        let task = &live;
        let mut extras = Vec::with_capacity(extra_projects.len());
        for p in extra_projects {
            extras.push(live_project(&mut tx, *p).await?);
        }
        let extra_projects = extras.as_slice();
        let mut sanctioned = task.sanctioned;
        if let Some(parent) = task.parent_id {
            // The parent's status and the covering rule, read under the write lock.
            let row: Option<(String, Option<bool>)> = sqlx::query_as(
                "SELECT status,
                        sanctioned = 1 AND (requires_plan = 0 OR plan_state = 'approved')
                          AND owner_session_id = ?2
                          AND status IN ('planning', 'claimed', 'blocked', 'review')
                   FROM tasks WHERE id = ?1",
            )
            .bind(parent.to_string())
            .bind(cover.map(|s| s.to_string()))
            .fetch_optional(&mut *tx)
            .await?;
            if row.as_ref().is_some_and(|(status, _)| status == "planning") {
                tx.commit().await?;
                return Ok(TaskInsert::ParentPlanning);
            }
            // The placement, re-decided under the same lock: a running parent that has its own
            // work (or already had a parent put above it) takes the subtask beside it instead.
            let running: Option<i64> = sqlx::query_scalar(concat!(
                "SELECT 1 FROM tasks t
                  WHERE t.id = ?1 AND t.status IN ('claimed', 'blocked')
                    AND (EXISTS (SELECT 1 FROM task_events e
                                  WHERE e.task_id = t.id AND e.kind = 'moved_under_new_parent')
                         OR (",
                parent_above_rule!(),
                "))"
            ))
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
                  WHERE t.id = ?1
                    AND (t.project_id = ?2
                         OR EXISTS (SELECT 1 FROM task_projects p
                                     WHERE p.task_id = t.id AND p.project_id = ?2))",
            )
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
        let id = req.task.to_string();
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // The guard, as a read under the write lock.
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks t
              WHERE t.id = ?1 AND t.parent_id IS ?2 AND t.status IN ('claimed', 'blocked')
                AND ",
            parent_above_rule!()
        ))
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
        // The new parent is held by the running task's holder, as read here; project, creator
        // and chain ids resolve through merges, under the write lock.
        let (parent, child, claimed) = parent_above_rows(req, &running);
        let parent = live_task(&mut tx, &parent).await?;
        let child = live_task(&mut tx, &child).await?;
        insert_task_row(&mut tx, &parent, req.token).await?;
        // The running task's participating projects move up to the new parent (a subtask
        // belongs to one project); the new subtask is in one of them or the parent's own.
        sqlx::query(
            "INSERT INTO task_projects (task_id, project_id)
             SELECT ?1, project_id FROM task_projects WHERE task_id = ?2 AND project_id <> ?3
             ON CONFLICT DO NOTHING",
        )
        .bind(parent.id.to_string())
        .bind(&id)
        .bind(parent.project_id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM task_projects WHERE task_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE tasks SET parent_id = ?, version = version + 1, updated_at = ? WHERE id = ?",
        )
        .bind(parent.id.to_string())
        .bind(ts::enc(req.moved_event.at))
        .bind(&id)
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
            Some((a, s)) => (Some(a.to_string()), Some(s.to_string())),
            None => (None, None),
        };
        let id = req.task.to_string();
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // The guard, as a read under the write lock (a no-op addition writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = ?1 AND parent_id IS NULL AND status NOT IN ('done', 'cancelled')
               AND (?2 IS NULL OR created_by_agent_id = ?2
                    OR (owner_session_id = ?3
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))"
        ))
        .bind(&id)
        .bind(&agent)
        .bind(&session)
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
                "INSERT INTO task_projects (task_id, project_id) VALUES (?, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(&id)
            .bind(project.to_string())
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if inserted {
                added.push(*project);
                let name: String =
                    sqlx::query_scalar("SELECT display_name FROM projects WHERE id = ?")
                        .bind(project.to_string())
                        .fetch_one(&mut *tx)
                        .await?;
                names.push(name);
            }
        }
        if !added.is_empty() {
            task = sqlx::query(concat!(
                "UPDATE tasks SET version = version + 1, updated_at = ? WHERE id = ? RETURNING ",
                task_cols!()
            ))
            .bind(ts::enc(req.event.at))
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(StoreError::from)
            .and_then(|row| task_from(&row))?;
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
            Some((a, s)) => (Some(a.to_string()), Some(s.to_string())),
            None => (None, None),
        };
        let id = req.task.to_string();
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // The guard, as a read under the write lock (a no-op change writes nothing).
        let guarded = sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
             WHERE id = ?1
               AND (?2 IS NULL OR created_by_agent_id = ?2
                    OR (owner_session_id = ?3
                        AND status IN ('planning', 'claimed', 'blocked', 'review')))"
        ))
        .bind(&id)
        .bind(&agent)
        .bind(&session)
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
             WHERE (task_id = ?1 AND target_id = ?2) OR (task_id = ?2 AND target_id = ?1)";
        let mut removed = Vec::new();
        for other in req.remove {
            let gone = sqlx::query(UNLINK)
                .bind(&id)
                .bind(other.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if gone > 0 {
                removed.push(*other);
            }
        }
        let mut added = Vec::new();
        for (target, kind) in req.add {
            let target_s = target.to_string();
            let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM tasks WHERE id = ?")
                .bind(&target_s)
                .fetch_optional(&mut *tx)
                .await?;
            if exists.is_none() {
                return Ok(Related::UnknownTarget(*target));
            }
            let same: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM task_links WHERE task_id = ? AND target_id = ? AND kind = ?",
            )
            .bind(&id)
            .bind(&target_s)
            .bind(kind.as_str())
            .fetch_optional(&mut *tx)
            .await?;
            if same.is_some() {
                continue;
            }
            sqlx::query(UNLINK)
                .bind(&id)
                .bind(&target_s)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO task_links (task_id, target_id, kind, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(&target_s)
            .bind(kind.as_str())
            .bind(ts::enc(req.event.at))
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
                "SELECT COUNT(*) FROM task_links WHERE task_id = ?1 OR target_id = ?1",
            )
            .bind(t.to_string())
            .fetch_one(&mut *tx)
            .await?;
            if n > i64::from(req.max_links) {
                return Ok(Related::TooMany(t));
            }
        }
        // A re-added duplicate link changes no link, only the cancellation below.
        if !added.is_empty() || !removed.is_empty() {
            task = sqlx::query(concat!(
                "UPDATE tasks SET version = version + 1, updated_at = ? WHERE id = ? RETURNING ",
                task_cols!()
            ))
            .bind(ts::enc(req.event.at))
            .bind(&id)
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
            Some((a, s)) => (Some(a.to_string()), Some(s.to_string())),
            None => (None, None),
        };
        let id = req.task.to_string();
        let parent = req.parent.to_string();
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // The whole guard as one read under the write lock; the ancestor walk rules out
        // cycles (the task is top-level, so it can only be the parent or an ancestor of it).
        let allowed: Option<i64> = sqlx::query(
            "WITH RECURSIVE ancestors(id, parent_id) AS (
                 SELECT id, parent_id FROM tasks WHERE id = ?4
                 UNION
                 SELECT t.id, t.parent_id FROM tasks t JOIN ancestors a ON t.id = a.parent_id
             )
             SELECT 1 AS ok FROM tasks t, tasks p
             WHERE t.id = ?1 AND p.id = ?4 AND t.parent_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM task_projects x WHERE x.task_id = t.id)
               AND (?2 IS NULL OR t.created_by_agent_id = ?2
                    OR (t.owner_session_id = ?3
                        AND t.status IN ('planning', 'claimed', 'blocked', 'review')))
               AND p.status NOT IN ('planning', 'done', 'cancelled')
               AND (p.project_id = t.project_id
                    OR EXISTS (SELECT 1 FROM task_projects x
                               WHERE x.task_id = p.id AND x.project_id = t.project_id))
               AND NOT EXISTS (SELECT 1 FROM ancestors a WHERE a.id = t.id)",
        )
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
                     SELECT id, parent_id FROM tasks WHERE id = ?2
                     UNION
                     SELECT t.id, t.parent_id FROM tasks t JOIN up ON t.id = up.parent_id),
                 down(id) AS (
                     SELECT id FROM tasks WHERE id = ?1
                     UNION
                     SELECT t.id FROM tasks t JOIN down ON t.parent_id = down.id)
             SELECT CAST(w.id AS TEXT) FROM down d JOIN tasks w ON w.id = d.id
              WHERE w.status = 'blocked' AND w.waiting_kind = 'task'
                AND w.waiting_task_id IN (SELECT id FROM up)
              ORDER BY w.created_at, w.id LIMIT 1",
        )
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
            "UPDATE tasks SET parent_id = ?, version = version + 1, updated_at = ? WHERE id = ?
             RETURNING ",
            task_cols!()
        ))
        .bind(&parent)
        .bind(ts::enc(req.event.at))
        .bind(&id)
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
             WHERE task_id = ?1 OR target_id = ?1 ORDER BY created_at, task_id, target_id",
        )
        .bind(task.to_string())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(TaskLink {
                task_id: uuid_of(&row.try_get::<String, _>("task_id")?)?,
                target_id: uuid_of(&row.try_get::<String, _>("target_id")?)?,
                kind: row
                    .try_get::<String, _>("kind")?
                    .parse()
                    .map_err(StoreError::Corrupt)?,
                created_at: ts::dec(&row.try_get::<String, _>("created_at")?)?,
            })
        })
        .collect()
    }

    async fn get_task(&self, id: TaskId) -> StoreResult<Option<Task>> {
        sqlx::query(concat!("SELECT ", task_cols!(), " FROM tasks WHERE id = ?"))
            .bind(id.to_string())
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
            "SELECT key, value, updated_at, updated_by FROM settings
              WHERE scope = ? ORDER BY key",
        )
        .bind(scope)
        .fetch_all(&mut *c)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(StoredSetting {
                    key: r.try_get("key")?,
                    value: json_of(r.try_get("value")?)?,
                    updated_at: ts::dec(r.try_get("updated_at")?)?,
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let scope = setting_scope(&mut tx, scope)
            .await?
            .ok_or(StoreError::NotFound("project"))?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE scope = ? AND key = ?")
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
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (scope, key) DO UPDATE SET
                         value = excluded.value,
                         updated_at = excluded.updated_at,
                         updated_by = excluded.updated_by",
                )
                .bind(&scope)
                .bind(key)
                .bind(v)
                .bind(ts::enc(now))
                .bind(by)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM settings WHERE scope = ? AND key = ?")
                    .bind(&scope)
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        sqlx::query(
            "INSERT INTO setting_events (scope, key, value, previous, at, actor)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&scope)
        .bind(key)
        .bind(&text)
        .bind(&previous)
        .bind(ts::enc(now))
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
            "SELECT seq, scope, key, value, previous, at, actor FROM setting_events
              WHERE scope = ? ORDER BY seq DESC LIMIT ?",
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
                    at: ts::dec(r.try_get("at")?)?,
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
              WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)",
        )
        .bind(project.to_string())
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
        sqlx::query(
            "INSERT INTO project_wake_settings
                 (project_id, auto_start, headless_enabled, headless_harness,
                  max_concurrent_runs, daily_run_cap, max_run_minutes, max_budget_usd,
                  updated_at)
             VALUES (COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1),
                     ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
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
        .bind(s.project_id.to_string())
        .bind(s.auto_start)
        .bind(s.headless_enabled)
        .bind(&s.headless_harness)
        .bind(i64::from(s.max_concurrent_runs))
        .bind(i64::from(s.daily_run_cap))
        .bind(i64::from(s.max_run_minutes))
        .bind(s.max_budget_usd)
        .bind(ts::enc(now))
        .execute(&self.pool)
        .await?;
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
             VALUES (1, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET
                 wake_paused = excluded.wake_paused,
                 headless_paused = excluded.headless_paused,
                 updated_at = excluded.updated_at",
        )
        .bind(s.wake_paused)
        .bind(s.headless_paused)
        .bind(ts::enc(now))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO wake_attempts
                 (id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                  outcome, detail, pr_url, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5,
                     COALESCE((SELECT merged_into FROM agents WHERE id = ?6), ?6),
                     ?7, ?8, ?9, ?10, ?11, ?12)",
        )
        .bind(a.id.to_string())
        .bind(a.kind.as_str())
        .bind(a.trigger.as_str())
        .bind(a.task_id.map(|t| t.to_string()))
        .bind(a.session_id.map(|s| s.to_string()))
        .bind(a.from_agent_id.map(|g| g.to_string()))
        .bind(a.runner_id.map(|r| r.to_string()))
        .bind(a.run_id.map(|r| r.to_string()))
        .bind(a.outcome.as_str())
        .bind(&a.detail)
        .bind(&a.pr_url)
        .bind(ts::enc(a.at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn last_wake_sent(&self, session: SessionId) -> StoreResult<Option<WakeAttempt>> {
        sqlx::query(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE session_id = ? AND kind = 'wake' AND outcome = 'sent'
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(session.to_string())
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(attempt_from)
        .transpose()
    }

    async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        let triggers = q.triggers.as_ref().map(|list| {
            format!(
                ",{},",
                list.iter()
                    .map(|t| t.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        });
        let session = q.session.map(|s| s.to_string());
        let task = q.task.map(|t| t.to_string());
        let from_agent = q.from_agent.map(|a| a.to_string());
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wake_attempts
              WHERE kind = ? AND outcome = ? AND created_at >= ?
                AND (? IS NULL OR session_id = ?)
                AND (? IS NULL OR task_id = ?)
                AND (? IS NULL
                     OR COALESCE((SELECT merged_into FROM agents WHERE id = from_agent_id),
                                 from_agent_id)
                        = COALESCE((SELECT merged_into FROM agents WHERE id = ?), ?))
                AND (? IS NULL OR instr(?, ',' || trigger || ',') > 0)",
        )
        .bind(q.kind.as_str())
        .bind(q.outcome.as_str())
        .bind(ts::enc(q.since))
        .bind(&session)
        .bind(&session)
        .bind(&task)
        .bind(&task)
        .bind(&from_agent)
        .bind(&from_agent)
        .bind(&from_agent)
        .bind(&triggers)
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // BEGIN IMMEDIATE takes the write lock first, so concurrent requests see one another.
        // Project, sender and chain ids resolve through merges under it, so the caps count
        // the surviving agent's and project's requests.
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
                sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?")
                    .bind(parent.to_string())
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
        sqlx::query_scalar::<_, String>(
            "SELECT project_id FROM task_projects WHERE task_id = ? ORDER BY project_id",
        )
        .bind(id.to_string())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|p| uuid_of(p))
        .collect()
    }

    async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<SessionId>> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let row = sqlx::query("SELECT wake_task_id, wake_until FROM sessions WHERE id = ?")
            .bind(session.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NotFound("session"))?;
        let task: Option<&str> = row.try_get("wake_task_id")?;
        let until: Option<&str> = row.try_get("wake_until")?;
        if let Some(channel) = channel {
            sqlx::query("UPDATE sessions SET wake_channel = ? WHERE id = ?")
                .bind(channel.as_str())
                .bind(session.to_string())
                .execute(&mut *tx)
                .await?;
        }
        let mut cleared = false;
        if let Some(state) = state {
            let busy = state == TurnState::Busy && until.is_some() && task.is_none();
            let reported_at = reported_at.map(ts::enc);
            // The guard is the rule: a report older than the stored one changes nothing.
            let applied = sqlx::query(
                "UPDATE sessions
                    SET turn_state_at = CASE WHEN ? <> turn_state THEN ? ELSE turn_state_at END,
                        turn_state = ?,
                        turn_reported_at = COALESCE(?, turn_reported_at),
                        wake_until = CASE WHEN ? THEN NULL ELSE wake_until END
                  WHERE id = ?
                    AND (? IS NULL OR turn_reported_at IS NULL OR turn_reported_at <= ?)",
            )
            .bind(state.as_str())
            .bind(ts::enc(now))
            .bind(state.as_str())
            .bind(&reported_at)
            .bind(busy)
            .bind(session.to_string())
            .bind(&reported_at)
            .bind(&reported_at)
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
        // One statement: SQLite takes the write lock before it evaluates the guard, so
        // concurrent reservers are serialised and exactly one sees the session free. The
        // same write lock orders it against claims and cancels: a new job's task must still
        // be routable by `list_queued`'s rule (sanctioned; open, or a lapsed claim; no other
        // live reservation), so a stale snapshot cannot reserve for a taken task.
        let task = r.task.map(|t| t.to_string());
        let done = sqlx::query(
            "UPDATE sessions
                SET wake_task_id = ?, wake_until = ?, last_woken_at = ?
              WHERE id = ?
                AND wake_channel <> 'none'
                AND turn_state = 'idle' AND turn_state_at <= ?
                AND last_heartbeat_at >= ?
                AND (wake_until IS NULL OR wake_until <= ?)
                AND (NOT ? OR NOT EXISTS (
                        SELECT 1 FROM tasks t
                         WHERE t.owner_session_id = sessions.id
                           AND t.status IN ('planning', 'claimed', 'blocked', 'review')))
                AND (NOT ? OR ? IS NULL OR EXISTS (
                        SELECT 1 FROM tasks t
                         WHERE t.id = ?
                           AND t.sanctioned = 1
                           AND (t.status = 'open'
                                OR (t.status IN ('claimed', 'planning')
                                    AND t.lease_expires_at <= ?))
                           AND NOT EXISTS (SELECT 1 FROM sessions o
                                            WHERE o.wake_task_id = t.id AND o.wake_until > ?
                                              AND o.id <> sessions.id)))",
        )
        .bind(&task)
        .bind(ts::enc(r.until))
        .bind(ts::enc(r.now))
        .bind(r.session.to_string())
        .bind(ts::enc(r.idle_before))
        .bind(ts::enc(r.live_since))
        .bind(ts::enc(r.now))
        .bind(r.new_job)
        .bind(r.new_job)
        .bind(&task)
        .bind(&task)
        .bind(ts::enc(r.now))
        .bind(ts::enc(r.now))
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE id = ? AND wake_until IS NOT NULL
                AND (wake_task_id IS NULL OR wake_task_id = ?)",
        )
        .bind(session.to_string())
        .bind(task.map(|t| t.to_string()))
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    async fn clear_task_reservations(&self, task: TaskId) -> StoreResult<Vec<SessionId>> {
        let mut ids = sqlx::query_scalar::<_, String>(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE wake_task_id = ? RETURNING id",
        )
        .bind(task.to_string())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|s| uuid_of(s))
        .collect::<StoreResult<Vec<SessionId>>>()?;
        ids.sort_by_key(|s| s.as_uuid());
        Ok(ids)
    }

    async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        let now = ts::enc(now);
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let expired =
            sqlx::query("SELECT id, wake_task_id FROM sessions WHERE wake_until <= ? ORDER BY id")
                .bind(&now)
                .fetch_all(&mut *tx)
                .await?
                .iter()
                .map(|row| Ok((uuid_of(row.try_get("id")?)?, opt_uuid(row, "wake_task_id")?)))
                .collect::<StoreResult<Vec<_>>>()?;
        sqlx::query(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL WHERE wake_until <= ?",
        )
        .bind(&now)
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
             WHERE s.last_heartbeat_at >= ?
               AND s.turn_state = 'idle' AND s.turn_state_at <= ?
               AND s.wake_channel <> 'none'
               AND (s.wake_until IS NULL OR s.wake_until <= ?)
             ORDER BY s.last_woken_at NULLS FIRST, s.turn_state_at, s.id"
        );
        sqlx::query(sql)
            .bind(ts::enc(live_since))
            .bind(ts::enc(idle_before))
            .bind(ts::enc(now))
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        let now = ts::enc(now);
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
               WHERE sanctioned = 1
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= ?))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.wake_task_id = tasks.id AND s.wake_until > ?)
               ORDER BY COALESCE((SELECT MAX(e.created_at) FROM task_events e
                                   WHERE e.task_id = tasks.id AND e.kind = 'queued'),
                                 tasks.lease_expires_at, tasks.created_at),
                        tasks.id"
        ))
        .bind(&now)
        .bind(&now)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    async fn list_tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        let (mode, since) = filter.done.parts();
        let sql = list_tasks_sql(filter);
        sqlx::query(sql)
            .bind(filter.project.map(|p| p.to_string()))
            .bind(filter.status.map(|s| s.as_str()))
            .bind(filter.owner.map(|a| a.to_string()))
            .bind(filter.parent.map(|p| p.to_string()))
            .bind(filter.top_level)
            .bind(mode)
            .bind(since.map(ts::enc))
            .bind(filter.title.as_deref().map(like_pattern))
            .bind(filter.after.map(|t| t.to_string()))
            .bind(filter.limit.map_or(-1, i64::from))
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
        let listed = serde_json::to_string(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
            .expect("strings serialize");
        let rows: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE sub(id) AS (
                 SELECT id FROM tasks
                  WHERE id IN (SELECT value FROM json_each(?1)) AND status = 'done'
                 UNION
                 SELECT t.id FROM tasks t JOIN sub ON t.parent_id = sub.id)
             UPDATE tasks SET acked_at = ?2
              WHERE id IN (SELECT id FROM sub) AND status = 'done' AND acked_at IS NULL
              RETURNING id",
        )
        .bind(listed)
        .bind(ts::enc(now))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|s| uuid_of(s)).collect()
    }

    async fn count_tasks(&self, filter: &TaskFilter) -> StoreResult<u64> {
        let (mode, since) = filter.done.parts();
        let sql = count_tasks_sql(filter);
        let n: i64 = sqlx::query_scalar(sql)
            .bind(filter.project.map(|p| p.to_string()))
            .bind(filter.status.map(|s| s.as_str()))
            .bind(filter.owner.map(|a| a.to_string()))
            .bind(filter.parent.map(|p| p.to_string()))
            .bind(filter.top_level)
            .bind(mode)
            .bind(since.map(ts::enc))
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
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note, payload, created_at
             FROM task_events WHERE task_id = ? ORDER BY created_at, id",
        )
        .bind(id.to_string())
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
        before: Option<uuid::Uuid>,
        limit: u32,
    ) -> StoreResult<Vec<TaskEvent>> {
        sqlx::query(
            "SELECT id, task_id, kind, actor_agent_id, actor_session_id, note, payload, created_at
             FROM task_events
             WHERE task_id = ?1 AND (?2 IS NULL OR kind = ?2)
               AND (?3 IS NULL
                    OR (created_at, id) < (SELECT b.created_at, b.id FROM task_events b
                                           WHERE b.id = ?3))
             ORDER BY created_at DESC, id DESC LIMIT ?4",
        )
        .bind(id.to_string())
        .bind(kind.map(|k| k.as_str()))
        .bind(before.map(|b| b.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(event_from)
        .collect()
    }

    async fn claim_task(&self, task: TaskId, req: &ClaimRequest) -> StoreResult<ClaimAttempt> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
        // The write lock taken by BEGIN IMMEDIATE is SQLite's equivalent of SKIP LOCKED:
        // no other writer can pick the same row between this SELECT and the UPDATE.
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let req = &live_claim(&mut tx, req).await?;
        let project = live_project(&mut tx, project).await?;
        let c = &req.claimant;
        let home = c.project.map(|p| p.to_string());
        // Same reclaimable set as the claim guard minus same-agent takeover: open work and
        // abandoned (expired) claims. `claim_locked` then applies the full guard.
        let picked: Option<String> = sqlx::query_scalar(concat!(
            "SELECT id FROM tasks
              WHERE project_id = ?
                AND (status = 'open'
                     OR (status IN ('claimed', 'planning') AND lease_expires_at < ?))
                AND ",
            eligible!(),
            " ORDER BY created_at, id LIMIT 1"
        ))
        .bind(project.to_string())
        .bind(ts::enc(req.now))
        .bind(&c.harness)
        .bind(&c.host)
        .bind(&home)
        .bind(&home)
        .fetch_optional(&mut *tx)
        .await?;
        let claimed = match picked {
            Some(id) => claim_locked(&mut tx, uuid_of(&id)?, req).await?.claimed,
            None => None,
        };
        tx.commit().await?;
        Ok(claimed)
    }

    async fn transition_task(&self, req: &TransitionRequest) -> StoreResult<Option<Transitioned>> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let done = transition_in(&mut tx, req, None).await?;
        tx.commit().await?;
        Ok(done)
    }

    async fn edit_task(&self, req: &EditRequest<'_>) -> StoreResult<Option<Task>> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let previous: Option<(String, String)> =
            sqlx::query_as("SELECT title, body FROM tasks WHERE id = ?")
                .bind(req.task.to_string())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((title, body)) = previous else {
            return Ok(None);
        };
        let updated = sqlx::query(concat!(
            "UPDATE tasks
                SET title = COALESCE(?1, title), body = COALESCE(?2, body),
                    version = version + 1, updated_at = ?3
              WHERE id = ?4
                AND status NOT IN ('done', 'cancelled')
                AND (created_by_agent_id = ?5
                     OR (owner_session_id = ?6
                         AND status IN ('planning', 'claimed', 'blocked', 'review')))
              RETURNING ",
            task_cols!()
        ))
        .bind(req.title)
        .bind(req.body)
        .bind(ts::enc(req.event.at))
        .bind(req.task.to_string())
        .bind(req.agent.to_string())
        .bind(req.session.to_string())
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
                            WHERE task_id = ? AND actor_session_id = ?
                              AND kind IN ('claimed', 'lease_expired_takeover'))",
        )
        .bind(task.to_string())
        .bind(session.to_string())
        .fetch_one(&self.pool)
        .await?)
    }

    async fn extend_session_leases(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        default_ttl: TimeDuration,
    ) -> StoreResult<u64> {
        // Timestamps are fixed-width text, so the per-task expiry is computed in Rust; the
        // write transaction keeps the select and the updates consistent.
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let live: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT id, lease_ttl_secs FROM tasks
             WHERE owner_session_id = ? AND status IN ('claimed', 'planning')
               AND lease_expires_at >= ?",
        )
        .bind(session.to_string())
        .bind(ts::enc(now))
        .fetch_all(&mut *tx)
        .await?;
        for (id, ttl) in &live {
            let ttl = ttl.map_or(default_ttl, TimeDuration::seconds);
            sqlx::query("UPDATE tasks SET lease_expires_at = ? WHERE id = ?")
                .bind(ts::enc(now + ttl))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(live.len() as u64)
    }

    async fn record_workspace(&self, w: &WorkspaceWrite<'_>) -> StoreResult<Vec<Task>> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        // The tasks the write may touch, read under the write lock: the one task an explicit
        // write names (when its creator or holder asks), else every task the session holds.
        let rows = match w.explicit {
            Some((task, agent)) => {
                let agent = live_agent(&mut tx, agent).await?;
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE id = ? AND status NOT IN ('done', 'cancelled')
                       AND (created_by_agent_id = ?
                            OR (owner_session_id = ?
                                AND status IN ('planning', 'claimed', 'blocked', 'review')))"
                ))
                .bind(task.to_string())
                .bind(agent.to_string())
                .bind(w.session.to_string())
                .fetch_all(&mut *tx)
                .await?
            }
            None => {
                sqlx::query(concat!(
                    "SELECT ",
                    task_cols!(),
                    " FROM tasks
                     WHERE owner_session_id = ?
                       AND status IN ('planning', 'claimed', 'blocked', 'review')
                     ORDER BY id"
                ))
                .bind(w.session.to_string())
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
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (task_id) DO UPDATE
                    SET host = excluded.host, path = excluded.path, branch = excluded.branch,
                        explicit = excluded.explicit, pin_session = excluded.pin_session,
                        updated_at = excluded.updated_at",
            )
            .bind(task.id.to_string())
            .bind(&next.host)
            .bind(&next.path)
            .bind(&next.branch)
            .bind(next.explicit)
            .bind(next.pin_session.map(|s| s.to_string()))
            .bind(ts::enc(w.now))
            .execute(&mut *tx)
            .await?;
            let event = TaskEvent {
                id: uuid::Uuid::now_v7(),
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
            changed.push(task);
        }
        tx.commit().await?;
        Ok(changed)
    }

    async fn task_workspace(&self, task: TaskId) -> StoreResult<Option<Workspace>> {
        let row = sqlx::query(
            "SELECT host, path, branch, explicit, updated_at FROM task_workspaces
              WHERE task_id = ?",
        )
        .bind(task.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| {
            let at: String = r.try_get("updated_at")?;
            Ok(Workspace {
                host: r.try_get("host")?,
                path: r.try_get("path")?,
                branch: r.try_get("branch")?,
                explicit: r.try_get("explicit")?,
                updated_at: ts::dec(&at)?,
            })
        })
        .transpose()
    }

    async fn insert_message(
        &self,
        message: &Message,
        token: Option<TokenId>,
    ) -> StoreResult<Message> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let stored = insert_message(&mut tx, message, token).await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn insert_human_reply(
        &self,
        message: &Message,
        now: OffsetDateTime,
    ) -> StoreResult<Message> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let stored = insert_message(&mut tx, message, None).await?;
        if let Some(original) = message.reply_to {
            sqlx::query(
                "UPDATE message_recipients
                    SET acked_at = ?1, delivered_at = COALESCE(delivered_at, ?1),
                        read_at = COALESCE(read_at, ?1)
                  WHERE message_id = ?2 AND recipient_agent_id IS NULL
                    AND recipient_session_id IS NULL AND acked_at IS NULL",
            )
            .bind(ts::enc(now))
            .bind(original.to_string())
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
            " FROM messages m WHERE m.id = ?"
        ))
        .bind(id.to_string())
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
        let now = ts::enc(now);
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        materialize(&mut tx, to).await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            message_cols!(),
            ", r.rowid AS r_rowid, r.delivered_at AS r_delivered_at, r.read_at AS r_read_at
             FROM message_recipients r JOIN messages m ON m.id = r.message_id
             WHERE r.acked_at IS NULL AND ",
            inbox_rows!(),
            " AND (?3 IS NULL OR m.project_id = ?3)
              AND (?4 IS NULL OR m.task_id = ?4)
              AND (?5 IS NULL OR m.importance = ?5)
              AND (?7 IS NULL
                   OR (CASE m.importance WHEN 'urgent' THEN 2 WHEN 'high' THEN 1 ELSE 0 END)
                      >= ?7)
             ORDER BY m.seq LIMIT ?6"
        ))
        .bind(&agent)
        .bind(&session)
        .bind(filter.project.map(|p| p.to_string()))
        .bind(filter.task.map(|t| t.to_string()))
        .bind(filter.importance.map(|i| i.as_str()))
        .bind(filter.limit.map_or(-1, i64::from))
        .bind(filter.min_importance.map(|i| i.rank()))
        .fetch_all(&mut *tx)
        .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in &rows {
            let delivered: Option<&str> = row.try_get("r_delivered_at")?;
            let delivered_at = match delivered {
                Some(t) => ts::dec(t)?,
                None => {
                    sqlx::query("UPDATE message_recipients SET delivered_at = ? WHERE rowid = ?")
                        .bind(&now)
                        .bind(row.try_get::<i64, _>("r_rowid")?)
                        .execute(&mut *tx)
                        .await?;
                    ts::dec(&now)?
                }
            };
            let read: Option<&str> = row.try_get("r_read_at")?;
            items.push(InboxItem {
                message: message_from(row)?,
                delivered_at,
                read_at: read.map(ts::dec).transpose()?,
            });
        }
        tx.commit().await?;
        Ok(items)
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
                    SET acked_at = ?3, acked_by_session_id = ?2,
                        delivered_at = COALESCE(delivered_at, ?3)
                  WHERE message_id = ?4 AND acked_at IS NULL AND ",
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
                    SET read_at = ?3, delivered_at = COALESCE(delivered_at, ?3)
                  WHERE message_id = ?4 AND read_at IS NULL AND ",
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
            " AND (?3 IS NULL OR m.importance = ?3)) + (SELECT COUNT(*) FROM messages m WHERE ",
            pending_messages!(),
            " AND (?3 IS NULL OR m.importance = ?3))"
        ))
        .bind(&agent)
        .bind(&session)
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
            " FROM messages_fts JOIN messages m ON m.seq = messages_fts.rowid
             WHERE messages_fts MATCH ?1 AND (?2 IS NULL OR m.project_id = ?2)
             ORDER BY m.seq DESC LIMIT ?3"
        ))
        .bind(fts_query(query))
        .bind(project.map(|p| p.to_string()))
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
            " FROM messages m WHERE m.task_id = ? ORDER BY m.seq"
        ))
        .bind(task.to_string())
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
             WHERE m.task_id = ?1
               AND (?2 IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = ?2))
             ORDER BY m.seq DESC LIMIT ?3"
        ))
        .bind(task.to_string())
        .bind(before.map(|b| b.to_string()))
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
             WHERE (?1 IS NULL OR m.project_id = ?1)
               AND (?2 IS NULL OR m.seq < (SELECT b.seq FROM messages b WHERE b.id = ?2))
             ORDER BY m.seq DESC LIMIT ?3"
        ))
        .bind(project.map(|p| p.to_string()))
        .bind(before.map(|b| b.to_string()))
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
             ORDER BY m.seq LIMIT ?2"
        ))
        .bind(Option::<String>::None)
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
        .bind(Option::<String>::None)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| uuid_of(row.try_get("task_id")?))
        .collect()
    }

    async fn message_receipts(&self, ids: &[MessageId]) -> StoreResult<Vec<MessageReceipt>> {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let row = sqlx::query(
                "SELECT COUNT(*) AS n_rows, COUNT(delivered_at) AS n_delivered,
                        COUNT(read_at) AS n_read,
                        EXISTS (SELECT 1 FROM messages r WHERE r.reply_to = ?1) AS replied
                 FROM message_recipients WHERE message_id = ?1",
            )
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
            let count = |name: &str| -> StoreResult<u32> {
                let n: i64 = row.try_get(name)?;
                Ok(u32::try_from(n).unwrap_or(u32::MAX))
            };
            out.push(MessageReceipt {
                id: *id,
                recipients: count("n_rows")?,
                delivered: count("n_delivered")?,
                read: count("n_read")?,
                replied: row.try_get::<i64, _>("replied")? != 0,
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
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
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
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (harness, dedupe_key) DO UPDATE SET
                     input_tokens = MAX(usage_records.input_tokens, excluded.input_tokens),
                     output_tokens = MAX(usage_records.output_tokens, excluded.output_tokens),
                     cache_write_5m_tokens = MAX(usage_records.cache_write_5m_tokens,
                                                 excluded.cache_write_5m_tokens),
                     cache_write_1h_tokens = MAX(usage_records.cache_write_1h_tokens,
                                                 excluded.cache_write_1h_tokens),
                     cache_read_tokens = MAX(usage_records.cache_read_tokens,
                                             excluded.cache_read_tokens),
                     reasoning_tokens = MAX(usage_records.reasoning_tokens,
                                            excluded.reasoning_tokens)
                 WHERE usage_records.token_id = excluded.token_id
                 RETURNING id, model, speed, input_tokens, output_tokens, cache_write_5m_tokens,
                           cache_write_1h_tokens, cache_read_tokens, reasoning_tokens",
            )
            .bind(id.to_string())
            .bind(&batch.agent.harness)
            .bind(&r.key)
            .bind(batch.session.to_string())
            .bind(agent.to_string())
            .bind(project.map(|p| p.to_string()))
            .bind(batch.token.to_string())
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
            .bind(ts::enc(r.occurred_at))
            .bind(ts::enc(batch.now))
            .fetch_optional(&mut *tx)
            .await?;
            // No row: another token already holds this key. Its counts are not ours to merge.
            let Some(row) = row else {
                written.duplicate += 1;
                continue;
            };
            let stored: UsageId = uuid_of(row.try_get("id")?)?;
            if stored == id {
                written.inserted += 1;
                let tasks = held_tasks(&mut tx, batch.session, r.occurred_at).await?;
                let parts = tasks.len().max(1) as i64;
                let tasks: Vec<Option<String>> = if tasks.is_empty() {
                    vec![None]
                } else {
                    tasks.into_iter().map(Some).collect()
                };
                for task in tasks {
                    sqlx::query(
                        "INSERT INTO usage_allocations (usage_id, task_id, parts) VALUES (?, ?, ?)",
                    )
                    .bind(id.to_string())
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
                sqlx::query("UPDATE usage_records SET cost_micros = ?, price_ref = ? WHERE id = ?")
                    .bind(priced.as_ref().map(|p| p.cost_micros))
                    .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                    .bind(stored.to_string())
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
             FROM usage_records WHERE harness = ? AND dedupe_key = ?",
        )
        .bind(harness)
        .bind(key)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let id: &str = row.try_get("id")?;
        let allocations = sqlx::query(
            "SELECT task_id, parts FROM usage_allocations
             WHERE usage_id = ? ORDER BY COALESCE(task_id, '')",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|a| Ok((opt_uuid(a, "task_id")?, a.try_get("parts")?)))
        .collect::<StoreResult<Vec<_>>>()?;
        Ok(Some(StoredUsage {
            id: uuid_of(id)?,
            harness: row.try_get("harness")?,
            session: uuid_of(row.try_get("session_id")?)?,
            agent: uuid_of(row.try_get("agent_id")?)?,
            project: opt_uuid(&row, "project_id")?,
            model: row.try_get("model")?,
            counts: counts_from(&row)?,
            speed: row.try_get("speed")?,
            billing: parse_text(row.try_get("billing")?)?,
            cost_micros: row.try_get("cost_micros")?,
            price_ref: row.try_get("price_ref")?,
            parser: row.try_get("parser")?,
            harness_session_id: row.try_get("harness_session_id")?,
            occurred_at: ts::dec(row.try_get("occurred_at")?)?,
            received_at: ts::dec(row.try_get("received_at")?)?,
            allocations,
        }))
    }

    async fn usage_summary(
        &self,
        filter: &UsageFilter,
        group: UsageGroup,
    ) -> StoreResult<Vec<UsageRow>> {
        let (mode, task) = match filter.task {
            None => (0, None),
            Some(TaskScope::NoTask) => (1, None),
            Some(TaskScope::Task { id, subtasks }) => (if subtasks { 3 } else { 2 }, Some(id)),
        };
        sqlx::query(usage_summary_sql(group))
            .bind(filter.from.map(ts::enc))
            .bind(filter.to.map(ts::enc))
            .bind(filter.project.map(|p| p.to_string()))
            .bind(filter.agent.map(|a| a.to_string()))
            .bind(filter.harness.as_deref())
            .bind(filter.host.as_deref())
            .bind(filter.model.as_deref())
            .bind(filter.billing.map(|b| b.as_str()))
            .bind(mode)
            .bind(task.map(|t| t.to_string()))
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
             WHERE (?1 IS NULL OR occurred_at >= ?1)
               AND (?2 = 0 OR cost_micros IS NULL)
               AND (?3 IS NULL OR id > ?3)
             ORDER BY id LIMIT ?4",
        )
        .bind(since.map(ts::enc))
        .bind(unpriced_only)
        .bind(after.map(|a| a.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|r| {
            Ok(RepriceRow {
                id: uuid_of(r.try_get("id")?)?,
                model: r.try_get("model")?,
                speed: r.try_get("speed")?,
                counts: counts_from(r)?,
            })
        })
        .collect()
    }

    async fn set_usage_costs(&self, costs: &[(UsageId, Option<Priced>)]) -> StoreResult<()> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        for (id, priced) in costs {
            sqlx::query("UPDATE usage_records SET cost_micros = ?, price_ref = ? WHERE id = ?")
                .bind(priced.as_ref().map(|p| p.cost_micros))
                .bind(priced.as_ref().map(|p| p.price_ref.as_str()))
                .bind(id.to_string())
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
                 SELECT ?10 UNION ALL SELECT t.id FROM tasks t JOIN tree ON t.parent_id = tree.id)
             SELECT ", $key, " AS key,
                    COUNT(DISTINCT r.id) AS requests,
                    COUNT(DISTINCT r.session_id) AS sessions,
                    COALESCE(SUM(r.input_tokens * 1.0 / a.parts), 0.0) AS input,
                    COALESCE(SUM(r.output_tokens * 1.0 / a.parts), 0.0) AS output,
                    COALESCE(SUM((r.cache_write_5m_tokens + r.cache_write_1h_tokens) * 1.0
                                 / a.parts), 0.0) AS cache_write,
                    COALESCE(SUM(r.cache_read_tokens * 1.0 / a.parts), 0.0) AS cache_read,
                    COALESCE(SUM(r.cost_micros * 1.0 / a.parts), 0.0) AS cost_micros,
                    COUNT(DISTINCT CASE WHEN r.cost_micros IS NULL THEN r.id END) AS unpriced,
                    COUNT(DISTINCT CASE WHEN r.billing <> 'api' THEN r.id END) AS estimated,
                    COALESCE(SUM(CASE WHEN r.billing <> 'api'
                                      THEN r.cost_micros * 1.0 / a.parts END), 0.0)
                        AS estimated_cost_micros
             FROM usage_records r
             JOIN usage_allocations a ON a.usage_id = r.id
             JOIN agents g ON g.id = r.agent_id
             WHERE (?1 IS NULL OR r.occurred_at >= ?1)
               AND (?2 IS NULL OR r.occurred_at < ?2)
               AND (?3 IS NULL OR COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id) = ?3)
               AND (?4 IS NULL OR COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id) = ?4)
               AND (?5 IS NULL OR r.harness = ?5)
               AND (?6 IS NULL OR g.host = ?6)
               AND (?7 IS NULL OR r.model = ?7)
               AND (?8 IS NULL OR r.billing = ?8)
               AND (?9 = 0
                    OR (?9 = 1 AND a.task_id IS NULL)
                    OR (?9 = 2 AND a.task_id = ?10)
                    OR (?9 = 3 AND a.task_id IN (SELECT id FROM tree)))",
            $group_by
        )
    };
}

fn usage_summary_sql(group: UsageGroup) -> &'static str {
    match group {
        UsageGroup::Total => usage_sql!("NULL", ""),
        UsageGroup::Project => usage_sql!(
            "COALESCE((SELECT merged_into FROM projects WHERE id = r.project_id), r.project_id)",
            " GROUP BY 1"
        ),
        UsageGroup::Task => usage_sql!("a.task_id", " GROUP BY 1"),
        UsageGroup::Agent => usage_sql!(
            "COALESCE((SELECT merged_into FROM agents WHERE id = r.agent_id), r.agent_id)",
            " GROUP BY 1"
        ),
        UsageGroup::Harness => usage_sql!("r.harness", " GROUP BY 1"),
        UsageGroup::Host => usage_sql!("g.host", " GROUP BY 1"),
        UsageGroup::Model => usage_sql!("r.model", " GROUP BY 1"),
        UsageGroup::Day => usage_sql!("substr(r.occurred_at, 1, 10)", " GROUP BY 1"),
        UsageGroup::Hour => usage_sql!("substr(r.occurred_at, 1, 13)", " GROUP BY 1"),
    }
}

fn counts_from(row: &SqliteRow) -> StoreResult<UsageCounts> {
    Ok(UsageCounts {
        input: row.try_get("input_tokens")?,
        output: row.try_get("output_tokens")?,
        cache_write_5m: row.try_get("cache_write_5m_tokens")?,
        cache_write_1h: row.try_get("cache_write_1h_tokens")?,
        cache_read: row.try_get("cache_read_tokens")?,
        reasoning: row.try_get("reasoning_tokens")?,
    })
}

/// The tasks (id text) `session` held at `at`: claimed by it (a `claimed`, which covers a
/// resume and a same-agent takeover, or a `lease_expired_takeover`) at or before `at`, with
/// no release, finish or claim by another session after that claim and up to `at`. A
/// session that re-claimed a task it still held has two qualifying claims, hence `DISTINCT`.
async fn held_tasks(
    conn: &mut SqliteConnection,
    session: SessionId,
    at: OffsetDateTime,
) -> StoreResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT e.task_id FROM task_events e
         WHERE e.kind IN ('claimed', 'lease_expired_takeover')
           AND e.actor_session_id = ?1 AND e.created_at <= ?2
           AND NOT EXISTS (SELECT 1 FROM task_events x
             WHERE x.task_id = e.task_id AND x.created_at > e.created_at
               AND x.created_at <= ?2
               AND (x.kind IN ('released', 'done', 'cancelled', 'force_released')
                    OR (x.kind IN ('claimed', 'lease_expired_takeover')
                        AND x.actor_session_id IS NOT ?1)))",
    )
    .bind(session.to_string())
    .bind(ts::enc(at))
    .fetch_all(conn)
    .await?)
}

/// Inserts the `tasks` row of `task` as given (ids already resolved through merges).
async fn insert_task_row(
    tx: &mut SqliteConnection,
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
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 ?, ?)",
    )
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
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Writes a new task's rows (the task, its extra projects, its first event and message)
/// inside the caller's transaction.
async fn write_task_rows(
    tx: &mut SqliteConnection,
    task: &Task,
    extra_projects: &[ProjectId],
    token: Option<TokenId>,
    event: &TaskEvent,
    first_message: &Message,
) -> StoreResult<()> {
    insert_task_row(&mut *tx, task, token).await?;
    for project in extra_projects {
        sqlx::query(
            "INSERT INTO task_projects (task_id, project_id) VALUES (?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(task.id.to_string())
        .bind(project.to_string())
        .execute(&mut *tx)
        .await?;
    }
    insert_event(&mut *tx, event, token).await?;
    insert_message(&mut *tx, first_message, token).await?;
    Ok(())
}

async fn find_request_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    from: AgentId,
    project: ProjectId,
    dedupe_key: &str,
    since: OffsetDateTime,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
           WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)
             AND project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?2), ?2)
             AND request_dedupe_key = ?3
             AND created_at >= ?4
           ORDER BY created_at DESC, id DESC LIMIT 1"
    ))
    .bind(from.to_string())
    .bind(project.to_string())
    .bind(dedupe_key)
    .bind(ts::enc(since))
    .fetch_optional(ex)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

async fn count_requests_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= ?2",
    )
    .bind(from.to_string())
    .bind(ts::enc(since))
    .fetch_one(ex)
    .await?;
    to_u32(n)
}

async fn oldest_request_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<Option<OffsetDateTime>> {
    let oldest: Option<String> = sqlx::query_scalar(
        "SELECT MIN(created_at) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= ?2",
    )
    .bind(from.to_string())
    .bind(ts::enc(since))
    .fetch_one(ex)
    .await?;
    oldest.as_deref().map(ts::dec).transpose()
}

async fn count_pending_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    project: ProjectId,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)
            AND status = 'requested'",
    )
    .bind(project.to_string())
    .fetch_one(ex)
    .await?;
    to_u32(n)
}
