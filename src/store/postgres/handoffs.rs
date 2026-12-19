//! Session handoffs: handoff rows and their guarded transitions, per-session runtime, and
//! re-keying a session's work to the session that continues it.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{
    Actor, AgentId, HandoffId, HandoffState, HandoffTrigger, SessionId, TaskEvent, TaskEventKind,
    TaskId,
};
use crate::store::{
    CONSUMABLE, ContextReading, Handoff, HandoffChange, HandoffQuery, NewHandoff, RekeyMatch,
    RekeyOutcome, RuntimeReport, SessionRuntime, StoreResult, handed_off_note, handed_off_payload,
    handoff_edge_ok,
};

use super::PostgresStore;
use super::common::{begin, insert_event, live_agent, live_project, opt_id, parse_text, task_lock};

macro_rules! cols {
    () => {
        "id, project_id, agent_id, session_id, to_session_id, trigger, requested_by, task_id,
    state, context_percent, body, reset_mode, driver, compose_count, detail, created_at,
    composed_at, saved_at, reset_at, consumed_at, updated_at, origin"
    };
}

macro_rules! runtime_cols {
    () => {
        "session_id, harness_session, harness_pid, driver, driver_usable, pane_id,
    context_percent, context_tokens, context_window, context_source, context_at, context_low_at,
    updated_at"
    };
}

fn opt_text<T: std::str::FromStr<Err = String>>(r: &PgRow, col: &str) -> StoreResult<Option<T>> {
    let v: Option<&str> = r.try_get(col)?;
    v.map(parse_text).transpose()
}

fn handoff_from(r: &PgRow) -> StoreResult<Handoff> {
    let count: i32 = r.try_get("compose_count")?;
    Ok(Handoff {
        id: r.try_get::<Uuid, _>("id")?.into(),
        project_id: r.try_get::<Uuid, _>("project_id")?.into(),
        agent_id: r.try_get::<Uuid, _>("agent_id")?.into(),
        session_id: r.try_get::<Uuid, _>("session_id")?.into(),
        to_session_id: opt_id(r, "to_session_id")?,
        trigger: parse_text(r.try_get("trigger")?)?,
        requested_by: parse_text(r.try_get("requested_by")?)?,
        origin: opt_text(r, "origin")?,
        task_id: opt_id(r, "task_id")?,
        state: parse_text(r.try_get("state")?)?,
        context_percent: r.try_get("context_percent")?,
        body: r.try_get("body")?,
        reset_mode: opt_text(r, "reset_mode")?,
        driver: opt_text(r, "driver")?,
        compose_count: u32::try_from(count).unwrap_or(0),
        detail: r.try_get("detail")?,
        created_at: r.try_get("created_at")?,
        composed_at: r.try_get("composed_at")?,
        saved_at: r.try_get("saved_at")?,
        reset_at: r.try_get("reset_at")?,
        consumed_at: r.try_get("consumed_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn runtime_from(r: &PgRow) -> StoreResult<SessionRuntime> {
    let pid: Option<i64> = r.try_get("harness_pid")?;
    let percent: Option<f64> = r.try_get("context_percent")?;
    let source: Option<String> = r.try_get("context_source")?;
    let at: Option<OffsetDateTime> = r.try_get("context_at")?;
    let context = match (percent, source, at) {
        (Some(percent), Some(source), Some(at)) => Some(ContextReading {
            percent,
            tokens: r.try_get("context_tokens")?,
            window: r.try_get("context_window")?,
            source,
            at,
        }),
        _ => None,
    };
    Ok(SessionRuntime {
        session_id: r.try_get::<Uuid, _>("session_id")?.into(),
        harness_session: r.try_get("harness_session")?,
        harness_pid: pid.and_then(|p| u32::try_from(p).ok()),
        driver: opt_text(r, "driver")?,
        driver_usable: r.try_get("driver_usable")?,
        pane_id: r.try_get("pane_id")?,
        context,
        context_low_at: r.try_get("context_low_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn state_texts(states: &[HandoffState]) -> Vec<String> {
    states.iter().map(|s| s.as_str().to_string()).collect()
}

/// A session's agent, resolved through `merged_into`.
async fn session_agent(c: &mut PgConnection, session: SessionId) -> StoreResult<Option<AgentId>> {
    let agent: Option<Uuid> = sqlx::query_scalar("SELECT agent_id FROM sessions WHERE id = $1")
        .bind(session.as_uuid())
        .fetch_optional(&mut *c)
        .await?;
    match agent {
        Some(a) => Ok(Some(live_agent(c, a.into()).await?)),
        None => Ok(None),
    }
}

impl PostgresStore {
    pub(super) async fn create_handoff(&self, h: &NewHandoff) -> StoreResult<Option<Handoff>> {
        let mut tx = begin(&self.db).await?;
        let project = live_project(&mut tx, h.project).await?;
        let agent = live_agent(&mut tx, h.agent).await?;
        let row = sqlx::query(concat!(
            "INSERT INTO session_handoffs
                 (id, project_id, agent_id, session_id, trigger, requested_by, task_id, state,
                  context_percent, compose_count, detail, created_at, updated_at, origin)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'requested', $8, 0, $10, $9, $9, $11)
             ON CONFLICT DO NOTHING
             RETURNING ",
            cols!()
        ))
        .bind(HandoffId::new().as_uuid())
        .bind(project.as_uuid())
        .bind(agent.as_uuid())
        .bind(h.session.as_uuid())
        .bind(h.trigger.as_str())
        .bind(h.by.as_str())
        .bind(h.task.map(|t| t.as_uuid()))
        .bind(h.context_percent)
        .bind(h.now)
        .bind(h.detail.as_deref())
        .bind(h.origin.map(|o| o.as_str()))
        .fetch_optional(&mut *tx)
        .await?;
        let out = row.as_ref().map(handoff_from).transpose()?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn handoffs_of_sessions(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<Handoff>> {
        let ids: Vec<uuid::Uuid> = sessions.iter().map(|s| s.as_uuid()).collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE session_id = ANY($1) OR to_session_id = ANY($1)
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(handoff_from).collect()
    }

    pub(super) async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<Handoff>> {
        let mut c = self.db.read().await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs WHERE session_id = $1 AND state = ANY($2)"
        ))
        .bind(session.as_uuid())
        .bind(state_texts(&HandoffState::LIVE))
        .fetch_optional(&mut *c)
        .await?;
        row.as_ref().map(handoff_from).transpose()
    }

    pub(super) async fn get_handoff(&self, id: HandoffId) -> StoreResult<Option<Handoff>> {
        let mut c = self.db.read().await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs WHERE id = $1"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&mut *c)
        .await?;
        row.as_ref().map(handoff_from).transpose()
    }

    pub(super) async fn transition_handoff(
        &self,
        id: HandoffId,
        from: &[HandoffState],
        c: &HandoffChange<'_>,
    ) -> StoreResult<Option<Handoff>> {
        let from: Vec<HandoffState> = from
            .iter()
            .copied()
            .filter(|f| handoff_edge_ok(*f, c.to))
            .collect();
        if from.is_empty() {
            return Ok(None);
        }
        let mut tx = begin(&self.db).await?;
        let row = sqlx::query(concat!(
            "UPDATE session_handoffs
                SET state = $3,
                    body = COALESCE($4, body),
                    reset_mode = COALESCE($5, reset_mode),
                    driver = COALESCE($6, driver),
                    detail = COALESCE($7, detail),
                    compose_count = compose_count + CASE WHEN $8 THEN 1 ELSE 0 END,
                    composed_at = CASE WHEN $3 = 'composing' THEN $9 ELSE composed_at END,
                    saved_at = CASE WHEN $3 = 'saved' THEN $9 ELSE saved_at END,
                    reset_at = CASE WHEN $3 = 'resetting' THEN $9
                                    WHEN $3 = 'awaiting_clear' THEN COALESCE(reset_at, $9)
                                    ELSE reset_at END,
                    updated_at = $9
              WHERE id = $1 AND state = ANY($2)
              RETURNING ",
            cols!()
        ))
        .bind(id.as_uuid())
        .bind(state_texts(&from))
        .bind(c.to.as_str())
        .bind(c.body)
        .bind(c.reset_mode.map(|m| m.as_str()))
        .bind(c.driver.map(|d| d.as_str()))
        .bind(c.detail)
        .bind(c.bump_compose)
        .bind(c.now)
        .fetch_optional(&mut *tx)
        .await?;
        let out = row.as_ref().map(handoff_from).transpose()?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn list_handoffs(&self, q: &HandoffQuery) -> StoreResult<Vec<Handoff>> {
        let mut c = self.db.read().await?;
        let project = match q.project {
            Some(p) => Some(live_project(&mut c, p).await?.as_uuid()),
            None => None,
        };
        let agent = match q.agent {
            Some(a) => Some(live_agent(&mut c, a).await?.as_uuid()),
            None => None,
        };
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE ($1::uuid IS NULL OR agent_id = $1)
               AND ($2::uuid IS NULL OR session_id = $2)
               AND ($3::uuid IS NULL OR project_id = $3)
               AND (cardinality($4::text[]) = 0 OR state = ANY($4))
             ORDER BY created_at DESC, id DESC
             LIMIT $5"
        ))
        .bind(agent)
        .bind(q.session.map(|s| s.as_uuid()))
        .bind(project)
        .bind(state_texts(&q.states))
        .bind(q.limit())
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(handoff_from).collect()
    }

    pub(super) async fn due_handoffs(
        &self,
        composing_before: OffsetDateTime,
        resetting_before: OffsetDateTime,
    ) -> StoreResult<Vec<Handoff>> {
        let mut c = self.db.read().await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE (state = 'composing' AND composed_at < $1)
                OR (state = 'resetting' AND reset_at < $2)
             ORDER BY created_at, id"
        ))
        .bind(composing_before)
        .bind(resetting_before)
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(handoff_from).collect()
    }

    pub(super) async fn handoff_tick_due(
        &self,
        consumed_since: OffsetDateTime,
    ) -> StoreResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM session_handoffs
                             WHERE state IN ('requested', 'composing', 'saved', 'resetting',
                                             'awaiting_clear')
                                OR (state = 'consumed' AND consumed_at >= $1))",
        )
        .bind(consumed_since)
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn record_runtime(&self, r: &RuntimeReport<'_>) -> StoreResult<()> {
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "INSERT INTO session_runtime (session_id, updated_at) VALUES ($1, $2)
             ON CONFLICT (session_id) DO NOTHING",
        )
        .bind(r.session.as_uuid())
        .bind(r.now)
        .execute(&mut *tx)
        .await?;
        let ctx = r.context.as_ref();
        // Every right-hand side reads the row as it was, so the context condition (a reading
        // no older than the stored one) holds or fails for all five columns together.
        sqlx::query(
            "UPDATE session_runtime
                SET harness_session = CASE WHEN $2 THEN $3 ELSE harness_session END,
                    harness_pid = CASE WHEN $4 THEN $5 ELSE harness_pid END,
                    driver = CASE WHEN $6 THEN $7 ELSE driver END,
                    driver_usable = CASE WHEN $8 THEN $9 ELSE driver_usable END,
                    pane_id = CASE WHEN $10 THEN $11 ELSE pane_id END,
                    context_percent = CASE WHEN $12 AND (context_at IS NULL OR context_at <= $17)
                                           THEN $13 ELSE context_percent END,
                    context_tokens = CASE WHEN $12 AND (context_at IS NULL OR context_at <= $17)
                                          THEN $14 ELSE context_tokens END,
                    context_window = CASE WHEN $12 AND (context_at IS NULL OR context_at <= $17)
                                          THEN $15 ELSE context_window END,
                    context_source = CASE WHEN $12 AND (context_at IS NULL OR context_at <= $17)
                                          THEN $16 ELSE context_source END,
                    context_at = CASE WHEN $12 AND (context_at IS NULL OR context_at <= $17)
                                      THEN $17 ELSE context_at END,
                    context_low_at = GREATEST(context_low_at, $19),
                    updated_at = GREATEST(updated_at, $18)
              WHERE session_id = $1",
        )
        .bind(r.session.as_uuid())
        .bind(r.harness_session.is_some())
        .bind(r.harness_session)
        .bind(r.harness_pid.is_some())
        .bind(r.harness_pid.map(i64::from))
        .bind(r.driver.is_some())
        .bind(r.driver.flatten().map(|d| d.as_str()))
        .bind(r.driver_usable.is_some())
        .bind(r.driver_usable.unwrap_or(false))
        .bind(r.pane_id.is_some())
        .bind(r.pane_id.flatten())
        .bind(ctx.is_some())
        .bind(ctx.map(|c| c.percent))
        .bind(ctx.and_then(|c| c.tokens))
        .bind(ctx.and_then(|c| c.window))
        .bind(ctx.map(|c| c.source.as_str()))
        .bind(ctx.map(|c| c.at))
        .bind(r.now)
        .bind(r.context_low_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn session_runtime(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<SessionRuntime>> {
        let mut c = self.db.read().await?;
        let ids: Vec<Uuid> = sessions.iter().map(|s| s.as_uuid()).collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            runtime_cols!(),
            " FROM session_runtime WHERE session_id = ANY($1) ORDER BY session_id"
        ))
        .bind(&ids)
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(runtime_from).collect()
    }

    pub(super) async fn rekey_match(&self, m: &RekeyMatch<'_>) -> StoreResult<Option<Handoff>> {
        if m.harness_pid.is_none() && m.pane_id.is_none() {
            return Ok(None);
        }
        let mut c = self.db.read().await?;
        let agent = live_agent(&mut c, m.agent).await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs h
             WHERE h.agent_id = $1
               AND h.state IN ('resetting', 'awaiting_clear')
               AND h.saved_at >= $2
               AND h.session_id <> $3
               AND EXISTS (SELECT 1 FROM agents a WHERE a.id = $1 AND a.host = $4)
               AND EXISTS (SELECT 1 FROM session_runtime r
                            WHERE r.session_id = h.session_id
                              AND CASE WHEN $5::bigint IS NOT NULL THEN r.harness_pid = $5
                                       ELSE r.pane_id = $6 END)
             ORDER BY h.saved_at DESC, h.id DESC
             LIMIT 1"
        ))
        .bind(agent.as_uuid())
        .bind(m.since)
        .bind(m.to.as_uuid())
        .bind(m.host)
        .bind(m.harness_pid.map(i64::from))
        .bind(m.pane_id)
        .fetch_optional(&mut *c)
        .await?;
        row.as_ref().map(handoff_from).transpose()
    }

    pub(super) async fn rekey_session(
        &self,
        from: SessionId,
        to: SessionId,
        handoff: HandoffId,
        trigger: HandoffTrigger,
        now: OffsetDateTime,
    ) -> StoreResult<Option<RekeyOutcome>> {
        let mut tx = begin(&self.db).await?;
        task_lock(&mut tx).await?;
        let (Some(a), Some(b)) = (
            session_agent(&mut tx, from).await?,
            session_agent(&mut tx, to).await?,
        ) else {
            tx.rollback().await?;
            return Ok(None);
        };
        if a != b {
            tx.rollback().await?;
            return Ok(None);
        }
        let (f, t) = (from.as_uuid(), to.as_uuid());
        let held: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM tasks
              WHERE owner_session_id = $1 AND status IN ('planning', 'claimed', 'blocked', 'review')
              ORDER BY id",
        )
        .bind(f)
        .fetch_all(&mut *tx)
        .await?;
        let tasks: Vec<TaskId> = held.into_iter().map(TaskId::from).collect();
        let mut out = RekeyOutcome {
            tasks: tasks.clone(),
            ..RekeyOutcome::default()
        };
        if from != to {
            // Same holder on a new connection: the lease and its epoch stay.
            sqlx::query(
                "UPDATE tasks SET owner_session_id = $2, version = version + 1, updated_at = $3
                  WHERE owner_session_id = $1
                    AND status IN ('planning', 'claimed', 'blocked', 'review')",
            )
            .bind(f)
            .bind(t)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE task_workspaces SET pin_session = $2 WHERE pin_session = $1")
                .bind(f)
                .bind(t)
                .execute(&mut *tx)
                .await?;
            out.delegations = sqlx::query(
                "UPDATE delegations d SET session_id = $2
                  WHERE d.session_id = $1 AND d.status = 'active'
                    AND NOT EXISTS (SELECT 1 FROM delegations o
                                     WHERE o.session_id = $2
                                       AND (o.call_id = d.call_id
                                            OR o.harness_agent_id = d.harness_agent_id))",
            )
            .bind(f)
            .bind(t)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            out.wakes = sqlx::query(
                "UPDATE pending_wakes p SET session_id = $2
                  WHERE p.session_id = $1
                    AND NOT EXISTS (SELECT 1 FROM pending_wakes o
                                     WHERE o.session_id = $2
                                       AND o.task_id IS NOT DISTINCT FROM p.task_id)",
            )
            .bind(f)
            .bind(t)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            sqlx::query("DELETE FROM pending_wakes WHERE session_id = $1")
                .bind(f)
                .execute(&mut *tx)
                .await?;
            out.mail = sqlx::query(
                "UPDATE message_recipients m SET recipient_session_id = $2
                  WHERE m.recipient_session_id = $1 AND m.recipient_agent_id IS NULL
                    AND m.acked_at IS NULL
                    AND NOT EXISTS (SELECT 1 FROM message_recipients o
                                     WHERE o.message_id = m.message_id
                                       AND o.recipient_session_id = $2)",
            )
            .bind(f)
            .bind(t)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            let reserved = sqlx::query(
                "SELECT wake_task_id, wake_until FROM sessions
                  WHERE id = $1 AND wake_task_id IS NOT NULL FOR UPDATE",
            )
            .bind(f)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(r) = reserved {
                let task: Option<Uuid> = r.try_get("wake_task_id")?;
                let until: Option<OffsetDateTime> = r.try_get("wake_until")?;
                out.reservation = sqlx::query(
                    "UPDATE sessions SET wake_task_id = $2, wake_until = $3
                      WHERE id = $1 AND wake_task_id IS NULL",
                )
                .bind(t)
                .bind(task)
                .bind(until)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                sqlx::query(
                    "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL WHERE id = $1",
                )
                .bind(f)
                .execute(&mut *tx)
                .await?;
            }
        }
        for task in &tasks {
            let event = TaskEvent {
                id: Uuid::now_v7(),
                task_id: *task,
                at: now,
                actor: Actor::Agent(a, to),
                kind: TaskEventKind::HandedOff,
                note: Some(handed_off_note(from == to)),
                payload: Some(handed_off_payload(from, to, handoff, trigger)),
            };
            insert_event(&mut tx, &event, None).await?;
        }
        tx.commit().await?;
        Ok(Some(out))
    }

    pub(super) async fn retarget_handoff(
        &self,
        id: HandoffId,
        from: SessionId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>> {
        let mut tx = begin(&self.db).await?;
        let row = sqlx::query(concat!(
            "UPDATE session_handoffs SET to_session_id = $3, updated_at = $4
              WHERE id = $1 AND state = 'consumed' AND to_session_id = $2
              RETURNING ",
            cols!()
        ))
        .bind(id.as_uuid())
        .bind(from.as_uuid())
        .bind(to.as_uuid())
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let out = row.as_ref().map(handoff_from).transpose()?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn consume_handoff(
        &self,
        id: HandoffId,
        to: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Handoff>> {
        let mut tx = begin(&self.db).await?;
        let row = sqlx::query(concat!(
            "UPDATE session_handoffs
                SET state = 'consumed', to_session_id = $2, consumed_at = $3, updated_at = $3
              WHERE id = $1 AND consumed_at IS NULL AND state = ANY($4)
              RETURNING ",
            cols!()
        ))
        .bind(id.as_uuid())
        .bind(to.as_uuid())
        .bind(now)
        .bind(state_texts(&CONSUMABLE))
        .fetch_optional(&mut *tx)
        .await?;
        let out = row.as_ref().map(handoff_from).transpose()?;
        tx.commit().await?;
        Ok(out)
    }
}
