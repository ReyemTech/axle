//! Delegations: subagent dispatches, their launch reports and their subagents' activity.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{DelegationId, SessionId, TaskId};
use crate::store::{
    DEFAULT_SUBAGENT_TYPE, Delegation, DelegationActivity, DelegationDispatch, DelegationLaunch,
    DelegationQuery, StoreError, StoreResult, TaskHint, delegation_status,
};

use super::SqliteStore;
use super::common::{BEGIN_WRITE, live_agent, live_project, opt_uuid, parse_text, ts, uuid_of};

macro_rules! cols {
    () => {
        "id, session_id, agent_id, project_id, task_id, call_id, harness_agent_id,
    description, brief, model, subagent_type, isolation, output_path, status, created_at,
    last_activity_at, last_tool, finished_at"
    };
}

fn delegation_from(r: &SqliteRow, now: OffsetDateTime) -> StoreResult<Delegation> {
    let id: String = r.try_get("id")?;
    let session: String = r.try_get("session_id")?;
    let agent: String = r.try_get("agent_id")?;
    let status: String = r.try_get("status")?;
    let created: String = r.try_get("created_at")?;
    let last: String = r.try_get("last_activity_at")?;
    let finished: Option<String> = r.try_get("finished_at")?;
    let last_activity_at = ts::dec(&last)?;
    Ok(Delegation {
        id: uuid_of(&id)?,
        session_id: uuid_of(&session)?,
        agent_id: uuid_of(&agent)?,
        project_id: opt_uuid(r, "project_id")?,
        task_id: opt_uuid(r, "task_id")?,
        call_id: r.try_get("call_id")?,
        harness_agent_id: r.try_get("harness_agent_id")?,
        description: r.try_get("description")?,
        brief: r.try_get("brief")?,
        model: r.try_get("model")?,
        subagent_type: r.try_get("subagent_type")?,
        isolation: r.try_get("isolation")?,
        output_path: r.try_get("output_path")?,
        status: delegation_status(parse_text(&status)?, last_activity_at, now),
        created_at: ts::dec(&created)?,
        last_activity_at,
        last_tool: r.try_get("last_tool")?,
        finished_at: finished.as_deref().map(ts::dec).transpose()?,
    })
}

async fn get(
    c: &mut SqliteConnection,
    id: DelegationId,
    now: OffsetDateTime,
) -> StoreResult<Delegation> {
    let row = sqlx::query(concat!(
        "SELECT ",
        cols!(),
        " FROM delegations WHERE id = ?"
    ))
    .bind(id.to_string())
    .fetch_optional(&mut *c)
    .await?
    .ok_or(StoreError::NotFound("delegation"))?;
    delegation_from(&row, now)
}

/// The task a new dispatch links to (see `DelegationDispatch::task_hints`).
async fn linked_task(
    c: &mut SqliteConnection,
    d: &DelegationDispatch<'_>,
    agent: &str,
) -> StoreResult<Option<TaskId>> {
    for hint in d.task_hints {
        let query = match hint {
            TaskHint::Full(id) => sqlx::query_scalar(
                "SELECT id FROM tasks WHERE id = ? AND owner_agent_id = ?
                    AND status NOT IN ('done', 'cancelled')",
            )
            .bind(id.to_string()),
            TaskHint::Short(short) => sqlx::query_scalar(
                "SELECT id FROM tasks WHERE substr(id, -8) = ? AND owner_agent_id = ?
                    AND status NOT IN ('done', 'cancelled')
                  ORDER BY id DESC LIMIT 1",
            )
            .bind(short.clone()),
        };
        let found: Option<String> = query.bind(agent).fetch_optional(&mut *c).await?;
        if let Some(id) = found {
            return Ok(Some(uuid_of(&id)?));
        }
    }
    let held: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM tasks WHERE owner_session_id = ? AND status IN ('claimed', 'planning')
          LIMIT 2",
    )
    .bind(d.session.to_string())
    .fetch_all(&mut *c)
    .await?;
    match held.as_slice() {
        [only] => Ok(Some(uuid_of(only)?)),
        _ => Ok(None),
    }
}

/// Applies a launch report to an existing row (a `done` row stays done).
async fn apply_launch(
    c: &mut SqliteConnection,
    id: &str,
    l: &DelegationLaunch<'_>,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let now = ts::enc(now);
    sqlx::query(
        "UPDATE delegations
            SET harness_agent_id = COALESCE(?1, harness_agent_id),
                output_path = COALESCE(?2, output_path),
                status = CASE WHEN status = 'done' OR ?3 THEN 'done' ELSE 'active' END,
                finished_at = CASE WHEN ?3 AND finished_at IS NULL THEN ?4 ELSE finished_at END,
                last_activity_at = MAX(last_activity_at, ?4)
          WHERE id = ?5",
    )
    .bind(l.harness_agent_id)
    .bind(l.output_path)
    .bind(l.completed)
    .bind(&now)
    .bind(id)
    .execute(&mut *c)
    .await?;
    Ok(())
}

macro_rules! bump {
    ($where:literal) => {
        concat!(
            "UPDATE delegations
                SET last_activity_at = MAX(last_activity_at, ?1),
                    last_tool = COALESCE(?2, last_tool),
                    status = CASE WHEN ?3 THEN 'done' ELSE 'active' END,
                    finished_at = CASE WHEN ?3 AND finished_at IS NULL THEN ?1 ELSE finished_at END,
                    harness_agent_id = ?4
              WHERE ",
            $where,
            " RETURNING ",
            cols!()
        )
    };
}

impl SqliteStore {
    pub(super) async fn record_delegation(
        &self,
        d: &DelegationDispatch<'_>,
    ) -> StoreResult<Delegation> {
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let existing: Option<String> = match (d.call_id, &d.launch) {
            (Some(call), _) => {
                sqlx::query_scalar(
                    "SELECT id FROM delegations WHERE session_id = ? AND call_id = ?",
                )
                .bind(d.session.to_string())
                .bind(call)
                .fetch_optional(&mut *tx)
                .await?
            }
            (None, Some(_)) => {
                sqlx::query_scalar(
                    "SELECT id FROM delegations
                      WHERE session_id = ? AND call_id IS NULL AND harness_agent_id IS NULL
                        AND status = 'active' AND description = ?
                      ORDER BY created_at DESC, id DESC LIMIT 1",
                )
                .bind(d.session.to_string())
                .bind(d.description)
                .fetch_optional(&mut *tx)
                .await?
            }
            (None, None) => None,
        };
        let id = match existing {
            Some(id) => {
                if let Some(l) = &d.launch {
                    apply_launch(&mut tx, &id, l, d.now).await?;
                }
                id
            }
            None => {
                let agent = live_agent(&mut tx, d.agent).await?.to_string();
                let project = match d.project {
                    Some(p) => Some(live_project(&mut tx, p).await?.to_string()),
                    None => None,
                };
                let task = linked_task(&mut tx, d, &agent).await?;
                let (harness_agent, output, completed) = match &d.launch {
                    Some(l) => (l.harness_agent_id, l.output_path, l.completed),
                    None => (None, None, false),
                };
                let id = DelegationId::new().to_string();
                let now = ts::enc(d.now);
                sqlx::query(
                    "INSERT INTO delegations
                         (id, session_id, agent_id, project_id, task_id, call_id,
                          harness_agent_id, description, brief, model, subagent_type, isolation,
                          output_path, status, created_at, last_activity_at, finished_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(d.session.to_string())
                .bind(&agent)
                .bind(project)
                .bind(task.map(|t| t.to_string()))
                .bind(d.call_id)
                .bind(harness_agent)
                .bind(d.description)
                .bind(d.brief)
                .bind(d.model)
                .bind(d.subagent_type)
                .bind(d.isolation)
                .bind(output)
                .bind(if completed { "done" } else { "active" })
                .bind(&now)
                .bind(&now)
                .bind(completed.then(|| now.clone()))
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        let row = get(&mut tx, uuid_of(&id)?, d.now).await?;
        tx.commit().await?;
        Ok(row)
    }

    pub(super) async fn delegation_activity(
        &self,
        a: &DelegationActivity<'_>,
    ) -> StoreResult<Option<Delegation>> {
        // The common case, one statement: the subagent's delegation is already known.
        let now = ts::enc(a.now);
        let known = bump!("session_id = ?5 AND harness_agent_id = ?4 AND status <> 'done'");
        let row = sqlx::query(known)
            .bind(&now)
            .bind(a.tool)
            .bind(a.finish)
            .bind(a.harness_agent_id)
            .bind(a.session.to_string())
            .fetch_optional(&self.pool)
            .await?;
        if let Some(row) = row {
            return delegation_from(&row, a.now).map(Some);
        }
        // Not known yet: attach it to the session's oldest open dispatch of its type that has
        // no subagent id, unless a finished delegation already carries the id.
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let seen: Option<String> = sqlx::query_scalar(
            "SELECT id FROM delegations WHERE session_id = ? AND harness_agent_id = ? LIMIT 1",
        )
        .bind(a.session.to_string())
        .bind(a.harness_agent_id)
        .fetch_optional(&mut *tx)
        .await?;
        if seen.is_some() {
            return Ok(None);
        }
        let attach = bump!(
            "id = (SELECT id FROM delegations
                    WHERE session_id = ?5 AND harness_agent_id IS NULL
                      AND status IN ('active', 'lost')
                      AND (?6 IS NULL OR COALESCE(subagent_type, ?7) = ?6)
                    ORDER BY created_at, id LIMIT 1)"
        );
        let row = sqlx::query(attach)
            .bind(&now)
            .bind(a.tool)
            .bind(a.finish)
            .bind(a.harness_agent_id)
            .bind(a.session.to_string())
            .bind(a.agent_type)
            .bind(DEFAULT_SUBAGENT_TYPE)
            .fetch_optional(&mut *tx)
            .await?;
        let out = row.map(|r| delegation_from(&r, a.now)).transpose()?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn mark_delegations_lost(
        &self,
        session: SessionId,
        _now: OffsetDateTime,
    ) -> StoreResult<u64> {
        let done = sqlx::query(
            "UPDATE delegations SET status = 'lost' WHERE session_id = ? AND status = 'active'",
        )
        .bind(session.to_string())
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
              WHERE (?1 IS NULL OR task_id = ?1) AND (?2 IS NULL OR session_id = ?2)
              ORDER BY created_at, id"
        ))
        .bind(q.task.map(|t| t.to_string()))
        .bind(q.session.map(|s| s.to_string()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|r| delegation_from(r, now)).collect()
    }
}
