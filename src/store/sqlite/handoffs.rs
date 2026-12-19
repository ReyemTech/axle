//! Session handoffs: handoff rows and their guarded transitions, per-session runtime, and
//! re-keying a session's work to the session that continues it.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{
    Actor, AgentId, HandoffId, HandoffState, HandoffTrigger, SessionId, TaskEvent, TaskEventKind,
    TaskId,
};
use crate::store::{
    CONSUMABLE, ContextReading, Handoff, HandoffChange, HandoffQuery, NewHandoff, RekeyMatch,
    RekeyOutcome, RuntimeReport, SessionRuntime, StoreResult, handed_off_note, handed_off_payload,
    handoff_edge_ok,
};

use super::SqliteStore;
use super::common::{
    insert_event, live_agent, live_project, opt_ts, opt_uuid, parse_text, ts, uuid_of,
};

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

fn opt_text<T: std::str::FromStr<Err = String>>(
    r: &SqliteRow,
    col: &str,
) -> StoreResult<Option<T>> {
    let v: Option<&str> = r.try_get(col)?;
    v.map(parse_text).transpose()
}

fn handoff_from(r: &SqliteRow) -> StoreResult<Handoff> {
    let count: i64 = r.try_get("compose_count")?;
    Ok(Handoff {
        id: uuid_of(r.try_get("id")?)?,
        project_id: uuid_of(r.try_get("project_id")?)?,
        agent_id: uuid_of(r.try_get("agent_id")?)?,
        session_id: uuid_of(r.try_get("session_id")?)?,
        to_session_id: opt_uuid(r, "to_session_id")?,
        trigger: parse_text(r.try_get("trigger")?)?,
        requested_by: parse_text(r.try_get("requested_by")?)?,
        origin: opt_text(r, "origin")?,
        task_id: opt_uuid(r, "task_id")?,
        state: parse_text(r.try_get("state")?)?,
        context_percent: r.try_get("context_percent")?,
        body: r.try_get("body")?,
        reset_mode: opt_text(r, "reset_mode")?,
        driver: opt_text(r, "driver")?,
        compose_count: u32::try_from(count).unwrap_or(0),
        detail: r.try_get("detail")?,
        created_at: ts::dec(r.try_get("created_at")?)?,
        composed_at: opt_ts(r, "composed_at")?,
        saved_at: opt_ts(r, "saved_at")?,
        reset_at: opt_ts(r, "reset_at")?,
        consumed_at: opt_ts(r, "consumed_at")?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

fn runtime_from(r: &SqliteRow) -> StoreResult<SessionRuntime> {
    let pid: Option<i64> = r.try_get("harness_pid")?;
    let percent: Option<f64> = r.try_get("context_percent")?;
    let source: Option<String> = r.try_get("context_source")?;
    let at = opt_ts(r, "context_at")?;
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
    let usable: i64 = r.try_get("driver_usable")?;
    Ok(SessionRuntime {
        session_id: uuid_of(r.try_get("session_id")?)?,
        harness_session: r.try_get("harness_session")?,
        harness_pid: pid.and_then(|p| u32::try_from(p).ok()),
        driver: opt_text(r, "driver")?,
        driver_usable: usable != 0,
        pane_id: r.try_get("pane_id")?,
        context,
        context_low_at: opt_ts(r, "context_low_at")?,
        updated_at: ts::dec(r.try_get("updated_at")?)?,
    })
}

/// `states` as a JSON array of their texts, for `IN (SELECT value FROM json_each(?))`.
fn states_json(states: &[HandoffState]) -> String {
    serde_json::to_string(&states.iter().map(|s| s.as_str()).collect::<Vec<_>>())
        .expect("strings serialise")
}

/// A session's agent, resolved through `merged_into`.
async fn session_agent(
    c: &mut SqliteConnection,
    in_scope: &str,
    session: SessionId,
) -> StoreResult<Option<AgentId>> {
    let agent: Option<String> =
        sqlx::query_scalar("SELECT agent_id FROM sessions WHERE scope_id = ?1 AND id = ?2")
            .bind(in_scope)
            .bind(session.to_string())
            .fetch_optional(&mut *c)
            .await?;
    match agent {
        Some(a) => Ok(Some(live_agent(c, in_scope, uuid_of(&a)?).await?)),
        None => Ok(None),
    }
}

impl SqliteStore {
    pub(super) async fn create_handoff(&self, h: &NewHandoff) -> StoreResult<Option<Handoff>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let project = live_project(&mut tx, in_scope, h.project).await?;
        let agent = live_agent(&mut tx, in_scope, h.agent).await?;
        let now = ts::enc(h.now);
        let row = sqlx::query(concat!(
            "INSERT INTO session_handoffs
                 (scope_id, id, project_id, agent_id, session_id, trigger, requested_by,
                  task_id, state, context_percent, compose_count, detail, created_at,
                  updated_at, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'requested', ?9, 0, ?10, ?11, ?12, ?13)
             ON CONFLICT DO NOTHING
             RETURNING ",
            cols!()
        ))
        .bind(self.db.scope())
        .bind(HandoffId::new().to_string())
        .bind(project.to_string())
        .bind(agent.to_string())
        .bind(h.session.to_string())
        .bind(h.trigger.as_str())
        .bind(h.by.as_str())
        .bind(h.task.map(|t| t.to_string()))
        .bind(h.context_percent)
        .bind(h.detail.as_deref())
        .bind(&now)
        .bind(&now)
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
        let listed =
            serde_json::to_string(&sessions.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .expect("strings serialise");
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE scope_id = ?1
               AND (session_id IN (SELECT value FROM json_each(?2))
                    OR to_session_id IN (SELECT value FROM json_each(?2)))
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(self.db.scope())
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(handoff_from).collect()
    }

    pub(super) async fn live_handoff(&self, session: SessionId) -> StoreResult<Option<Handoff>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE scope_id = ?1 AND session_id = ?2 AND state IN (SELECT value FROM json_each(?3))"
        ))
        .bind(in_scope)
        .bind(session.to_string())
        .bind(states_json(&HandoffState::LIVE))
        .fetch_optional(&mut *c)
        .await?;
        row.as_ref().map(handoff_from).transpose()
    }

    pub(super) async fn get_handoff(&self, id: HandoffId) -> StoreResult<Option<Handoff>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs WHERE scope_id = ?1 AND id = ?2"
        ))
        .bind(in_scope)
        .bind(id.to_string())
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
        let in_scope = self.db.scope();
        let from: Vec<HandoffState> = from
            .iter()
            .copied()
            .filter(|f| handoff_edge_ok(*f, c.to))
            .collect();
        if from.is_empty() {
            return Ok(None);
        }
        let mut tx = self.db.write().await?;
        let row = sqlx::query(concat!(
            "UPDATE session_handoffs
                SET state = ?4,
                    body = COALESCE(?5, body),
                    reset_mode = COALESCE(?6, reset_mode),
                    driver = COALESCE(?7, driver),
                    detail = COALESCE(?8, detail),
                    compose_count = compose_count + CASE WHEN ?9 THEN 1 ELSE 0 END,
                    composed_at = CASE WHEN ?4 = 'composing' THEN ?10 ELSE composed_at END,
                    saved_at = CASE WHEN ?4 = 'saved' THEN ?10 ELSE saved_at END,
                    reset_at = CASE WHEN ?4 = 'resetting' THEN ?10
                                    WHEN ?4 = 'awaiting_clear' THEN COALESCE(reset_at, ?10)
                                    ELSE reset_at END,
                    updated_at = ?10
              WHERE scope_id = ?1 AND id = ?2 AND state IN (SELECT value FROM json_each(?3))
              RETURNING ",
            cols!()
        ))
        .bind(in_scope)
        .bind(id.to_string())
        .bind(states_json(&from))
        .bind(c.to.as_str())
        .bind(c.body)
        .bind(c.reset_mode.map(|m| m.as_str()))
        .bind(c.driver.map(|d| d.as_str()))
        .bind(c.detail)
        .bind(c.bump_compose)
        .bind(ts::enc(c.now))
        .fetch_optional(&mut *tx)
        .await?;
        let out = row.as_ref().map(handoff_from).transpose()?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn list_handoffs(&self, q: &HandoffQuery) -> StoreResult<Vec<Handoff>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let project = match q.project {
            Some(p) => Some(live_project(&mut c, in_scope, p).await?.to_string()),
            None => None,
        };
        let agent = match q.agent {
            Some(a) => Some(live_agent(&mut c, in_scope, a).await?.to_string()),
            None => None,
        };
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE scope_id = ?1 AND (?2 IS NULL OR agent_id = ?2)
               AND (?3 IS NULL OR session_id = ?3)
               AND (?4 IS NULL OR project_id = ?4)
               AND (?5 = '[]' OR state IN (SELECT value FROM json_each(?5)))
             ORDER BY created_at DESC, id DESC
             LIMIT ?6"
        ))
        .bind(in_scope)
        .bind(agent)
        .bind(q.session.map(|s| s.to_string()))
        .bind(project)
        .bind(states_json(&q.states))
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
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let rows = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE scope_id = ?1 AND ((state = 'composing' AND composed_at < ?2)
                OR (state = 'resetting' AND reset_at < ?3))
             ORDER BY created_at, id"
        ))
        .bind(in_scope)
        .bind(ts::enc(composing_before))
        .bind(ts::enc(resetting_before))
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(handoff_from).collect()
    }

    pub(super) async fn handoff_tick_due(
        &self,
        consumed_since: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let due: i64 = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM session_handoffs
                             WHERE scope_id = ?1
                               AND (state IN ('requested', 'composing', 'saved', 'resetting',
                                              'awaiting_clear')
                                    OR (state = 'consumed' AND consumed_at >= ?2)))",
        )
        .bind(in_scope)
        .bind(ts::enc(consumed_since))
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(due != 0)
    }

    pub(super) async fn record_runtime(&self, r: &RuntimeReport<'_>) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let session = r.session.to_string();
        let now = ts::enc(r.now);
        sqlx::query(
            "INSERT INTO session_runtime (scope_id, session_id, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (session_id) DO NOTHING",
        )
        .bind(in_scope)
        .bind(&session)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        let ctx = r.context.as_ref();
        // Every right-hand side reads the row as it was, so the context condition (a reading
        // no older than the stored one) holds or fails for all five columns together.
        sqlx::query(
            "UPDATE session_runtime
                SET harness_session = CASE WHEN ?3 THEN ?4 ELSE harness_session END,
                    harness_pid = CASE WHEN ?5 THEN ?6 ELSE harness_pid END,
                    driver = CASE WHEN ?7 THEN ?8 ELSE driver END,
                    driver_usable = CASE WHEN ?9 THEN ?10 ELSE driver_usable END,
                    pane_id = CASE WHEN ?11 THEN ?12 ELSE pane_id END,
                    context_percent = CASE WHEN ?13 AND (context_at IS NULL
                      OR context_at <= ?18) THEN ?14 ELSE context_percent END,
                    context_tokens = CASE WHEN ?13 AND (context_at IS NULL
                      OR context_at <= ?18) THEN ?15 ELSE context_tokens END,
                    context_window = CASE WHEN ?13 AND (context_at IS NULL
                      OR context_at <= ?18) THEN ?16 ELSE context_window END,
                    context_source = CASE WHEN ?13 AND (context_at IS NULL
                      OR context_at <= ?18) THEN ?17 ELSE context_source END,
                    context_at = CASE WHEN ?13 AND (context_at IS NULL OR context_at <= ?18) THEN
                      ?18 ELSE context_at END,
                    context_low_at = CASE WHEN ?20 IS NOT NULL
                                           AND (context_low_at IS NULL OR context_low_at < ?20)
                                          THEN ?20 ELSE context_low_at END,
                    updated_at = MAX(updated_at, ?19)
              WHERE scope_id = ?1 AND session_id = ?2",
        )
        .bind(in_scope)
        .bind(&session)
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
        .bind(ctx.map(|c| ts::enc(c.at)))
        .bind(&now)
        .bind(r.context_low_at.map(ts::enc))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn session_runtime(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<SessionRuntime>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let ids: Vec<String> = sessions.iter().map(|s| s.to_string()).collect();
        let rows = sqlx::query(concat!(
            "SELECT ",
            runtime_cols!(),
            " FROM session_runtime
             WHERE scope_id = ?1 AND session_id IN (SELECT value FROM json_each(?2))
             ORDER BY session_id"
        ))
        .bind(in_scope)
        .bind(serde_json::to_string(&ids).expect("strings serialise"))
        .fetch_all(&mut *c)
        .await?;
        rows.iter().map(runtime_from).collect()
    }

    pub(super) async fn rekey_match(&self, m: &RekeyMatch<'_>) -> StoreResult<Option<Handoff>> {
        let in_scope = self.db.scope();
        if m.harness_pid.is_none() && m.pane_id.is_none() {
            return Ok(None);
        }
        let mut c = self.db.read().await?;
        let agent = live_agent(&mut c, in_scope, m.agent).await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            cols!(),
            " FROM session_handoffs
             WHERE scope_id = ?1 AND agent_id = ?2
               AND state IN ('resetting', 'awaiting_clear')
               AND saved_at >= ?3
               AND session_id <> ?4
               AND EXISTS (SELECT 1 FROM agents a WHERE a.scope_id = ?1 AND a.id = ?2
                 AND a.host = ?5)
               AND EXISTS (SELECT 1 FROM session_runtime r
                            WHERE r.scope_id = ?1 AND r.session_id = session_handoffs.session_id
                              AND CASE WHEN ?6 IS NOT NULL THEN r.harness_pid = ?6
                                       ELSE r.pane_id = ?7 END)
             ORDER BY saved_at DESC, id DESC
             LIMIT 1"
        ))
        .bind(in_scope)
        .bind(agent.to_string())
        .bind(ts::enc(m.since))
        .bind(m.to.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let (Some(a), Some(b)) = (
            session_agent(&mut tx, in_scope, from).await?,
            session_agent(&mut tx, in_scope, to).await?,
        ) else {
            tx.rollback().await?;
            return Ok(None);
        };
        if a != b {
            tx.rollback().await?;
            return Ok(None);
        }
        let (f, t) = (from.to_string(), to.to_string());
        let at = ts::enc(now);
        let held: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM tasks
              WHERE scope_id = ?1 AND owner_session_id = ?2 AND status IN ('planning',
                'claimed', 'blocked', 'review')
              ORDER BY id",
        )
        .bind(in_scope)
        .bind(&f)
        .fetch_all(&mut *tx)
        .await?;
        let tasks: Vec<TaskId> = held
            .iter()
            .map(|id| uuid_of(id))
            .collect::<StoreResult<_>>()?;
        let mut out = RekeyOutcome {
            tasks: tasks.clone(),
            ..RekeyOutcome::default()
        };
        if from != to {
            // Same holder on a new connection: the lease and its epoch stay.
            sqlx::query(
                "UPDATE tasks SET owner_session_id = ?3, version = version + 1, updated_at = ?4
                  WHERE scope_id = ?1 AND owner_session_id = ?2
                    AND status IN ('planning', 'claimed', 'blocked', 'review')",
            )
            .bind(in_scope)
            .bind(&f)
            .bind(&t)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE task_workspaces SET pin_session = ?3 WHERE scope_id = ?1
                         AND pin_session = ?2",
            )
            .bind(in_scope)
            .bind(&f)
            .bind(&t)
            .execute(&mut *tx)
            .await?;
            out.delegations = sqlx::query(
                "UPDATE delegations SET session_id = ?3
                  WHERE scope_id = ?1 AND session_id = ?2 AND status = 'active'
                    AND NOT EXISTS (SELECT 1 FROM delegations o
                                     WHERE o.scope_id = ?1 AND o.session_id = ?3
                                       AND (o.call_id = delegations.call_id
                                            OR o.harness_agent_id
                                               = delegations.harness_agent_id))",
            )
            .bind(in_scope)
            .bind(&f)
            .bind(&t)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            out.wakes = sqlx::query(
                "UPDATE pending_wakes SET session_id = ?3
                  WHERE scope_id = ?1 AND session_id = ?2
                    AND NOT EXISTS (SELECT 1 FROM pending_wakes o
                                     WHERE o.scope_id = ?1 AND o.session_id = ?3
                                       AND o.task_id IS pending_wakes.task_id)",
            )
            .bind(in_scope)
            .bind(&f)
            .bind(&t)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            sqlx::query("DELETE FROM pending_wakes WHERE scope_id = ?1 AND session_id = ?2")
                .bind(in_scope)
                .bind(&f)
                .execute(&mut *tx)
                .await?;
            out.mail = sqlx::query(
                "UPDATE message_recipients SET recipient_session_id = ?3
                  WHERE scope_id = ?1 AND recipient_session_id = ?2 AND recipient_agent_id IS NULL
                    AND acked_at IS NULL
                    AND NOT EXISTS (SELECT 1 FROM message_recipients o
                                     WHERE o.scope_id = ?1
                                       AND o.message_id = message_recipients.message_id
                                       AND o.recipient_session_id = ?3)",
            )
            .bind(in_scope)
            .bind(&f)
            .bind(&t)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            let reserved = sqlx::query(
                "SELECT wake_task_id, wake_until FROM sessions
                  WHERE scope_id = ?1 AND id = ?2 AND wake_task_id IS NOT NULL",
            )
            .bind(in_scope)
            .bind(&f)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(r) = reserved {
                let task: Option<String> = r.try_get("wake_task_id")?;
                let until: Option<String> = r.try_get("wake_until")?;
                out.reservation = sqlx::query(
                    "UPDATE sessions SET wake_task_id = ?3, wake_until = ?4
                      WHERE scope_id = ?1 AND id = ?2 AND wake_task_id IS NULL",
                )
                .bind(in_scope)
                .bind(&t)
                .bind(task)
                .bind(until)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1;
                sqlx::query(
                    "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
                     WHERE scope_id = ?1 AND id = ?2",
                )
                .bind(in_scope)
                .bind(&f)
                .execute(&mut *tx)
                .await?;
            }
        }
        for task in &tasks {
            let event = TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: *task,
                at: now,
                actor: Actor::Agent(a, to),
                kind: TaskEventKind::HandedOff,
                note: Some(handed_off_note(from == to)),
                payload: Some(handed_off_payload(from, to, handoff, trigger)),
            };
            insert_event(&mut tx, in_scope, &event, None).await?;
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let row = sqlx::query(concat!(
            "UPDATE session_handoffs SET to_session_id = ?4, updated_at = ?5
              WHERE scope_id = ?1 AND id = ?2 AND state = 'consumed' AND to_session_id = ?3
              RETURNING ",
            cols!()
        ))
        .bind(in_scope)
        .bind(id.to_string())
        .bind(from.to_string())
        .bind(to.to_string())
        .bind(ts::enc(now))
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let now = ts::enc(now);
        let row = sqlx::query(concat!(
            "UPDATE session_handoffs
                SET state = 'consumed', to_session_id = ?3, consumed_at = ?4, updated_at = ?4
              WHERE scope_id = ?1 AND id = ?2 AND consumed_at IS NULL
                AND state IN (SELECT value FROM json_each(?5))
              RETURNING ",
            cols!()
        ))
        .bind(in_scope)
        .bind(id.to_string())
        .bind(to.to_string())
        .bind(&now)
        .bind(states_json(&CONSUMABLE))
        .fetch_optional(&mut *tx)
        .await?;
        let out = row.as_ref().map(handoff_from).transpose()?;
        tx.commit().await?;
        Ok(out)
    }
}
