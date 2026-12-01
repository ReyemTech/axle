//! Delegations: subagent dispatches, their launch reports and their subagents' activity.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{DelegationId, SessionId, TaskId};
use crate::store::{
    DEFAULT_SUBAGENT_TYPE, Delegation, DelegationActivity, DelegationDispatch, DelegationLaunch,
    DelegationQuery, HANDBACK_TOOL, SessionTool, StallDismissal, StallKind, StoreError,
    StoreResult, TaskHint, delegation_finished_at, delegation_status, handed_back,
};

use super::SqliteStore;
use super::common::{live_agent, live_project, opt_uuid, parse_text, ts, uuid_of};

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
    let last_tool: Option<String> = r.try_get("last_tool")?;
    let status = delegation_status(
        parse_text(&status)?,
        last_tool.as_deref(),
        last_activity_at,
        now,
    );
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
        status,
        created_at: ts::dec(&created)?,
        last_activity_at,
        last_tool,
        finished_at: delegation_finished_at(
            status,
            finished.as_deref().map(ts::dec).transpose()?,
            last_activity_at,
        ),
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

/// Whether `e` is a unique-index violation.
fn is_unique(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.is_unique_violation())
}

/// Applies a launch report to an existing row (a `done` row stays done). The launch's
/// subagent id is authoritative: another row of the session that SubagentStart attached it
/// to by guess gives it up first, with what that subagent did to it. A `done` it got from
/// the subagent (`finished_by` `subagent`, or unset on an older row) goes back to `active`
/// (its own subagent still runs) and moves, with its `finished_at`, to this row. A `done`
/// its task caused (`finished_by = 'task'`) stays: that row's task ended, and this one's
/// subagent may still run. Its call id stays.
async fn apply_launch(
    c: &mut SqliteConnection,
    session: SessionId,
    id: &str,
    l: &DelegationLaunch<'_>,
    now: OffsetDateTime,
) -> StoreResult<()> {
    if let Some(agent) = l.harness_agent_id {
        let guessed = sqlx::query(
            "SELECT id, status, finished_at, finished_by FROM delegations
              WHERE session_id = ? AND harness_agent_id = ? AND id <> ?",
        )
        .bind(session.to_string())
        .bind(agent)
        .bind(id)
        .fetch_optional(&mut *c)
        .await?;
        if let Some(g) = guessed {
            let other: String = g.try_get("id")?;
            let status: String = g.try_get("status")?;
            let finished: Option<String> = g.try_get("finished_at")?;
            let by: Option<String> = g.try_get("finished_by")?;
            let moves = status == "done" && by.as_deref() != Some("task");
            sqlx::query(
                "UPDATE delegations
                    SET harness_agent_id = NULL,
                        finished_at = CASE WHEN ?1 THEN NULL ELSE finished_at END,
                        finished_by = CASE WHEN ?1 THEN NULL ELSE finished_by END,
                        status = CASE WHEN ?1 THEN 'active' ELSE status END
                  WHERE id = ?2",
            )
            .bind(moves)
            .bind(&other)
            .execute(&mut *c)
            .await?;
            if moves {
                sqlx::query(
                    "UPDATE delegations
                        SET status = 'done', finished_at = COALESCE(finished_at, ?),
                            finished_by = 'subagent'
                      WHERE id = ?",
                )
                .bind(finished)
                .bind(id)
                .execute(&mut *c)
                .await?;
            }
        }
    }
    let now = ts::enc(now);
    sqlx::query(
        "UPDATE delegations
            SET harness_agent_id = COALESCE(?1, harness_agent_id),
                output_path = COALESCE(?2, output_path),
                status = CASE WHEN status = 'done' OR ?3 THEN 'done' ELSE 'active' END,
                finished_at = CASE WHEN ?3 AND finished_at IS NULL THEN ?4 ELSE finished_at END,
                finished_by = CASE WHEN ?3 THEN 'subagent' ELSE finished_by END,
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
                    last_tool = CASE WHEN ?6 THEN ?2 ELSE COALESCE(?2, last_tool) END,
                    status = CASE WHEN ?3 THEN 'done' WHEN ?6 THEN 'active'
                                  WHEN status = 'done' THEN 'done' ELSE 'active' END,
                    finished_at = CASE WHEN ?3 AND (finished_at IS NULL OR finished_by = 'task')
                                       THEN ?1
                                       WHEN ?3 OR NOT ?6 THEN finished_at ELSE NULL END,
                    finished_by = CASE WHEN ?3 THEN 'subagent' WHEN ?6 THEN NULL
                                       ELSE finished_by END,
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
        let mut tx = self.db.write().await?;
        let session = d.session.to_string();
        // The row this report is about: the call's, else the one already carrying the
        // launch's subagent id (SubagentStart attached it, whatever its status), else, with
        // no call id, the newest open dispatch of the same description with no subagent id.
        let mut existing: Option<String> = match d.call_id {
            Some(call) => {
                sqlx::query_scalar(
                    "SELECT id FROM delegations WHERE session_id = ? AND call_id = ?",
                )
                .bind(&session)
                .bind(call)
                .fetch_optional(&mut *tx)
                .await?
            }
            None => None,
        };
        let launch_agent = d.launch.as_ref().and_then(|l| l.harness_agent_id);
        if existing.is_none()
            && let Some(agent) = launch_agent
        {
            existing = sqlx::query_scalar(
                "UPDATE delegations SET call_id = COALESCE(call_id, ?3)
                  WHERE session_id = ?1 AND harness_agent_id = ?2 RETURNING id",
            )
            .bind(&session)
            .bind(agent)
            .bind(d.call_id)
            .fetch_optional(&mut *tx)
            .await?;
        }
        if existing.is_none() && d.call_id.is_none() && d.launch.is_some() {
            existing = sqlx::query_scalar(
                "SELECT id FROM delegations
                  WHERE session_id = ? AND call_id IS NULL AND harness_agent_id IS NULL
                    AND status = 'active' AND description = ?
                  ORDER BY created_at DESC, id DESC LIMIT 1",
            )
            .bind(&session)
            .bind(d.description)
            .fetch_optional(&mut *tx)
            .await?;
        }
        let id = match existing {
            Some(id) => {
                if let Some(l) = &d.launch {
                    apply_launch(&mut tx, d.session, &id, l, d.now).await?;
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
                          output_path, status, created_at, last_activity_at, finished_at, finished_by)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
                .bind(completed.then_some("subagent"))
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
        // The handback is the subagent's last call: recording it finishes the delegation,
        // whether or not its stop arrives.
        let finish = a.finish || handed_back(a.tool);
        // The common case, one statement: the subagent's delegation is already known. A done
        // one only records the activity, unless this is a SubagentStart (a resume).
        let now = ts::enc(a.now);
        let known = bump!("session_id = ?5 AND harness_agent_id = ?4");
        let mut tx = self.db.write().await?;
        let row = sqlx::query(known)
            .bind(&now)
            .bind(a.tool)
            .bind(finish)
            .bind(a.harness_agent_id)
            .bind(a.session.to_string())
            .bind(a.start)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        if let Some(row) = row {
            return delegation_from(&row, a.now).map(Some);
        }
        // Not known yet (whatever its status, a row carrying the id is known): attach it to
        // the session's oldest open dispatch of its type that has no subagent id. Under the
        // write lock, so a concurrent report for the same subagent has either attached it
        // (and this one bumps it) or waits; the unique index backs that up.
        let mut tx = self.db.write().await?;
        let row = sqlx::query(known)
            .bind(&now)
            .bind(a.tool)
            .bind(finish)
            .bind(a.harness_agent_id)
            .bind(a.session.to_string())
            .bind(a.start)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(row) = row {
            let out = delegation_from(&row, a.now)?;
            tx.commit().await?;
            return Ok(Some(out));
        }
        let attach = bump!(
            "id = (SELECT id FROM delegations
                    WHERE session_id = ?5 AND harness_agent_id IS NULL
                      AND status IN ('active', 'lost')
                      AND (?7 IS NULL OR COALESCE(subagent_type, ?8) = ?7)
                    ORDER BY created_at, id LIMIT 1)"
        );
        let attached = sqlx::query(attach)
            .bind(&now)
            .bind(a.tool)
            .bind(finish)
            .bind(a.harness_agent_id)
            .bind(a.session.to_string())
            .bind(a.start)
            .bind(a.agent_type)
            .bind(DEFAULT_SUBAGENT_TYPE)
            .fetch_optional(&mut *tx)
            .await;
        let row = match attached {
            Ok(row) => row,
            // Another row carries the id after all: a plain bump of that one.
            Err(e) if is_unique(&e) => {
                drop(tx);
                let mut tx = self.db.write().await?;
                let row = sqlx::query(known)
                    .bind(&now)
                    .bind(a.tool)
                    .bind(finish)
                    .bind(a.harness_agent_id)
                    .bind(a.session.to_string())
                    .bind(a.start)
                    .fetch_optional(&mut *tx)
                    .await?;
                tx.commit().await?;
                return row.map(|r| delegation_from(&r, a.now)).transpose();
            }
            Err(e) => return Err(e.into()),
        };
        let out = row.map(|r| delegation_from(&r, a.now)).transpose()?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn mark_delegations_lost(
        &self,
        session: SessionId,
        _now: OffsetDateTime,
    ) -> StoreResult<u64> {
        let mut tx = self.db.write().await?;
        // A subagent that handed its report back finished; it did not die with the context.
        sqlx::query(
            "UPDATE delegations
                SET status = 'done', finished_at = COALESCE(finished_at, last_activity_at),
                    finished_by = 'subagent'
              WHERE session_id = ?1 AND status IN ('active', 'lost') AND last_tool = ?2",
        )
        .bind(session.to_string())
        .bind(HANDBACK_TOOL)
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query(
            "UPDATE delegations SET status = 'lost' WHERE session_id = ? AND status = 'active'",
        )
        .bind(session.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }

    pub(super) async fn list_delegations(
        &self,
        q: &DelegationQuery,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Delegation>> {
        if q.task.is_none() && q.session.is_none() && q.agent.is_none() {
            return Ok(Vec::new());
        }
        // Newest first under the limit, then turned around: oldest first.
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM delegations
              WHERE (?1 IS NULL OR task_id = ?1) AND (?2 IS NULL OR session_id = ?2)
                AND (?3 IS NULL OR agent_id = ?3)
              ORDER BY created_at DESC, id DESC LIMIT ?4"
        ))
        .bind(q.task.map(|t| t.to_string()))
        .bind(q.session.map(|s| s.to_string()))
        .bind(q.agent.map(|a| a.to_string()))
        .bind(q.newest.map_or(-1, i64::from))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut out = rows
            .iter()
            .map(|r| delegation_from(r, now))
            .collect::<StoreResult<Vec<_>>>()?;
        out.reverse();
        Ok(out)
    }

    pub(super) async fn get_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM delegations WHERE id = ?"
        ))
        .bind(id.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|r| delegation_from(&r, now)).transpose()
    }

    pub(super) async fn record_session_tool(
        &self,
        session: SessionId,
        tool: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO session_tools (session_id, tool, at) VALUES (?1, ?2, ?3)
             ON CONFLICT (session_id) DO UPDATE SET tool = excluded.tool, at = excluded.at
              WHERE excluded.at >= session_tools.at",
        )
        .bind(session.to_string())
        .bind(tool)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn session_tools(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<SessionTool>> {
        let mut out = Vec::new();
        for s in sessions {
            let row = sqlx::query("SELECT tool, at FROM session_tools WHERE session_id = ?")
                .bind(s.to_string())
                .fetch_optional(&mut *self.db.read().await?)
                .await?;
            if let Some(r) = row {
                let at: String = r.try_get("at")?;
                out.push(SessionTool {
                    session: *s,
                    tool: r.try_get("tool")?,
                    at: ts::dec(&at)?,
                });
            }
        }
        Ok(out)
    }

    pub(super) async fn open_delegations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Delegation>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM delegations WHERE status = 'active'
              AND COALESCE(last_tool, '') <> 'SubagentHandback'
              ORDER BY created_at, id"
        ))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(|r| delegation_from(r, now)).collect()
    }

    pub(super) async fn release_delegation(
        &self,
        id: DelegationId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Delegation>> {
        let mut tx = self.db.write().await?;
        let row = sqlx::query(concat!(
            "UPDATE delegations SET status = 'lost'
              WHERE id = ? AND status = 'active'
                AND COALESCE(last_tool, '') <> 'SubagentHandback' RETURNING ",
            cols!()
        ))
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.map(|r| delegation_from(&r, now)).transpose()
    }

    pub(super) async fn dismiss_stall(
        &self,
        kind: StallKind,
        target: uuid::Uuid,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO stall_dismissals (kind, target_id, dismissed_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (kind, target_id) DO UPDATE SET dismissed_at = excluded.dismissed_at
              WHERE excluded.dismissed_at >= stall_dismissals.dismissed_at",
        )
        .bind(kind.as_str())
        .bind(target.to_string())
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn stall_dismissals(&self) -> StoreResult<Vec<StallDismissal>> {
        let rows = sqlx::query("SELECT kind, target_id, dismissed_at FROM stall_dismissals")
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        rows.iter()
            .map(|r| {
                let kind: String = r.try_get("kind")?;
                let target: String = r.try_get("target_id")?;
                let at: String = r.try_get("dismissed_at")?;
                Ok(StallDismissal {
                    kind: parse_text(&kind)?,
                    target: uuid_of(&target)?,
                    at: ts::dec(&at)?,
                })
            })
            .collect()
    }
}
