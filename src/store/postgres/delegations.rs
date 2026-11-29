//! Delegations: subagent dispatches, their launch reports and their subagents' activity.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{DelegationId, SessionId, TaskId};
use crate::store::{
    DEFAULT_SUBAGENT_TYPE, Delegation, DelegationActivity, DelegationDispatch, DelegationLaunch,
    DelegationQuery, StoreError, StoreResult, TaskHint, delegation_status,
};

use super::PostgresStore;
use super::common::{begin, live_agent, live_project, opt_id, parse_text, task_lock};

macro_rules! cols {
    () => {
        "id, session_id, agent_id, project_id, task_id, call_id, harness_agent_id,
    description, brief, model, subagent_type, isolation, output_path, status, created_at,
    last_activity_at, last_tool, finished_at"
    };
}

fn delegation_from(r: &PgRow, now: OffsetDateTime) -> StoreResult<Delegation> {
    let status: String = r.try_get("status")?;
    let last_activity_at: OffsetDateTime = r.try_get("last_activity_at")?;
    Ok(Delegation {
        id: r.try_get::<Uuid, _>("id")?.into(),
        session_id: r.try_get::<Uuid, _>("session_id")?.into(),
        agent_id: r.try_get::<Uuid, _>("agent_id")?.into(),
        project_id: opt_id(r, "project_id")?,
        task_id: opt_id(r, "task_id")?,
        call_id: r.try_get("call_id")?,
        harness_agent_id: r.try_get("harness_agent_id")?,
        description: r.try_get("description")?,
        brief: r.try_get("brief")?,
        model: r.try_get("model")?,
        subagent_type: r.try_get("subagent_type")?,
        isolation: r.try_get("isolation")?,
        output_path: r.try_get("output_path")?,
        status: delegation_status(parse_text(&status)?, last_activity_at, now),
        created_at: r.try_get("created_at")?,
        last_activity_at,
        last_tool: r.try_get("last_tool")?,
        finished_at: r.try_get("finished_at")?,
    })
}

async fn get(
    c: &mut PgConnection,
    id: DelegationId,
    now: OffsetDateTime,
) -> StoreResult<Delegation> {
    let row = sqlx::query(concat!(
        "SELECT ",
        cols!(),
        " FROM delegations WHERE id = $1"
    ))
    .bind(id.as_uuid())
    .fetch_optional(&mut *c)
    .await?
    .ok_or(StoreError::NotFound("delegation"))?;
    delegation_from(&row, now)
}

/// The task a new dispatch links to (see `DelegationDispatch::task_hints`). The caller holds
/// `TASK_LOCK`.
async fn linked_task(
    c: &mut PgConnection,
    d: &DelegationDispatch<'_>,
    agent: Uuid,
) -> StoreResult<Option<TaskId>> {
    for hint in d.task_hints {
        let found: Option<Uuid> = match hint {
            TaskHint::Full(id) => {
                sqlx::query_scalar(
                    "SELECT id FROM tasks WHERE id = $1 AND owner_agent_id = $2
                        AND status NOT IN ('done', 'cancelled')",
                )
                .bind(id.as_uuid())
                .bind(agent)
                .fetch_optional(&mut *c)
                .await?
            }
            TaskHint::Short(s) => {
                sqlx::query_scalar(
                    "SELECT id FROM tasks WHERE right(id::text, 8) = $1 AND owner_agent_id = $2
                        AND status NOT IN ('done', 'cancelled')
                      ORDER BY id DESC LIMIT 1",
                )
                .bind(s)
                .bind(agent)
                .fetch_optional(&mut *c)
                .await?
            }
        };
        if let Some(id) = found {
            return Ok(Some(id.into()));
        }
    }
    let held: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM tasks WHERE owner_session_id = $1 AND status IN ('claimed', 'planning')
          LIMIT 2",
    )
    .bind(d.session.as_uuid())
    .fetch_all(&mut *c)
    .await?;
    match held.as_slice() {
        [only] => Ok(Some((*only).into())),
        _ => Ok(None),
    }
}

/// Applies a launch report to an existing row (a `done` row stays done).
async fn apply_launch(
    c: &mut PgConnection,
    id: Uuid,
    l: &DelegationLaunch<'_>,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE delegations
            SET harness_agent_id = COALESCE($1, harness_agent_id),
                output_path = COALESCE($2, output_path),
                status = CASE WHEN status = 'done' OR $3 THEN 'done' ELSE 'active' END,
                finished_at = CASE WHEN $3 AND finished_at IS NULL THEN $4 ELSE finished_at END,
                last_activity_at = GREATEST(last_activity_at, $4)
          WHERE id = $5",
    )
    .bind(l.harness_agent_id)
    .bind(l.output_path)
    .bind(l.completed)
    .bind(now)
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

macro_rules! bump {
    ($where:literal) => {
        concat!(
            "UPDATE delegations
                SET last_activity_at = GREATEST(last_activity_at, $1),
                    last_tool = COALESCE($2, last_tool),
                    status = CASE WHEN $3 THEN 'done' ELSE 'active' END,
                    finished_at = CASE WHEN $3 AND finished_at IS NULL THEN $1 ELSE finished_at END,
                    harness_agent_id = $4
              WHERE ",
            $where,
            " RETURNING ",
            cols!()
        )
    };
}

impl PostgresStore {
    pub(super) async fn record_delegation(
        &self,
        d: &DelegationDispatch<'_>,
    ) -> StoreResult<Delegation> {
        // MERGE_LOCK shared first (`begin`): the agent and project resolved below stay live
        // until the commit.
        let mut tx = begin(&self.pool).await?;
        let find = |sql: &'static str| sqlx::query_scalar::<_, Uuid>(sql);
        let existing: Option<Uuid> = match (d.call_id, &d.launch) {
            (Some(call), _) => {
                find("SELECT id FROM delegations WHERE session_id = $1 AND call_id = $2")
                    .bind(d.session.as_uuid())
                    .bind(call)
                    .fetch_optional(&mut *tx)
                    .await?
            }
            (None, Some(_)) => {
                find(
                    "SELECT id FROM delegations
                      WHERE session_id = $1 AND call_id IS NULL AND harness_agent_id IS NULL
                        AND status = 'active' AND description = $2
                      ORDER BY created_at DESC, id DESC LIMIT 1 FOR UPDATE",
                )
                .bind(d.session.as_uuid())
                .bind(d.description)
                .fetch_optional(&mut *tx)
                .await?
            }
            (None, None) => None,
        };
        let id = match existing {
            Some(id) => id,
            None => {
                let agent = live_agent(&mut tx, d.agent).await?;
                let project = match d.project {
                    Some(p) => Some(live_project(&mut tx, p).await?),
                    None => None,
                };
                // A task is read and referenced: `TASK_LOCK` (after MERGE_LOCK), so the link
                // is decided against committed claims.
                task_lock(&mut tx).await?;
                let task = linked_task(&mut tx, d, agent.as_uuid()).await?;
                let (harness_agent, output, completed) = match &d.launch {
                    Some(l) => (l.harness_agent_id, l.output_path, l.completed),
                    None => (None, None, false),
                };
                let inserted: Option<Uuid> = sqlx::query_scalar(
                    "INSERT INTO delegations
                         (id, session_id, agent_id, project_id, task_id, call_id,
                          harness_agent_id, description, brief, model, subagent_type, isolation,
                          output_path, status, created_at, last_activity_at, finished_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                             $15, $16)
                     ON CONFLICT (session_id, call_id) DO NOTHING
                     RETURNING id",
                )
                .bind(DelegationId::new().as_uuid())
                .bind(d.session.as_uuid())
                .bind(agent.as_uuid())
                .bind(project.map(|p| p.as_uuid()))
                .bind(task.map(|t| t.as_uuid()))
                .bind(d.call_id)
                .bind(harness_agent)
                .bind(d.description)
                .bind(d.brief)
                .bind(d.model)
                .bind(d.subagent_type)
                .bind(d.isolation)
                .bind(output)
                .bind(if completed { "done" } else { "active" })
                .bind(d.now)
                .bind(completed.then_some(d.now))
                .fetch_optional(&mut *tx)
                .await?;
                match inserted {
                    Some(id) => {
                        let row = get(&mut tx, id.into(), d.now).await?;
                        tx.commit().await?;
                        return Ok(row);
                    }
                    // A concurrent report of the same call won: apply ours to its row.
                    None => {
                        find("SELECT id FROM delegations WHERE session_id = $1 AND call_id = $2")
                            .bind(d.session.as_uuid())
                            .bind(d.call_id)
                            .fetch_one(&mut *tx)
                            .await?
                    }
                }
            }
        };
        if let Some(l) = &d.launch {
            apply_launch(&mut tx, id, l, d.now).await?;
        }
        let row = get(&mut tx, id.into(), d.now).await?;
        tx.commit().await?;
        Ok(row)
    }

    pub(super) async fn delegation_activity(
        &self,
        a: &DelegationActivity<'_>,
    ) -> StoreResult<Option<Delegation>> {
        // One statement either way; no project, agent or task id is stored, so neither lock.
        let known = bump!("session_id = $5 AND harness_agent_id = $4 AND status <> 'done'");
        let row = sqlx::query(known)
            .bind(a.now)
            .bind(a.tool)
            .bind(a.finish)
            .bind(a.harness_agent_id)
            .bind(a.session.as_uuid())
            .fetch_optional(&self.pool)
            .await?;
        if let Some(row) = row {
            return delegation_from(&row, a.now).map(Some);
        }
        // Not known yet: attach it to the session's oldest open dispatch of its type that has
        // no subagent id, unless a finished delegation already carries the id. The candidate
        // is locked with SKIP LOCKED, so two subagents starting together take different rows.
        let attach = bump!(
            "id = (SELECT id FROM delegations
                    WHERE session_id = $5 AND harness_agent_id IS NULL
                      AND status IN ('active', 'lost')
                      AND ($6::text IS NULL OR COALESCE(subagent_type, $7) = $6::text)
                      AND NOT EXISTS (SELECT 1 FROM delegations s
                                       WHERE s.session_id = $5 AND s.harness_agent_id = $4)
                    ORDER BY created_at, id LIMIT 1 FOR UPDATE SKIP LOCKED)"
        );
        let row = sqlx::query(attach)
            .bind(a.now)
            .bind(a.tool)
            .bind(a.finish)
            .bind(a.harness_agent_id)
            .bind(a.session.as_uuid())
            .bind(a.agent_type)
            .bind(DEFAULT_SUBAGENT_TYPE)
            .fetch_optional(&self.pool)
            .await?;
        row.map(|r| delegation_from(&r, a.now)).transpose()
    }

    pub(super) async fn mark_delegations_lost(
        &self,
        session: SessionId,
        _now: OffsetDateTime,
    ) -> StoreResult<u64> {
        let done = sqlx::query(
            "UPDATE delegations SET status = 'lost' WHERE session_id = $1 AND status = 'active'",
        )
        .bind(session.as_uuid())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    pub(super) async fn list_delegations(
        &self,
        q: &DelegationQuery,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Delegation>> {
        if q.task.is_none() && q.session.is_none() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM delegations
              WHERE ($1::uuid IS NULL OR task_id = $1) AND ($2::uuid IS NULL OR session_id = $2)
              ORDER BY created_at, id"
        ))
        .bind(q.task.map(|t| t.as_uuid()))
        .bind(q.session.map(|s| s.as_uuid()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| delegation_from(r, now)).collect()
    }
}
