//! Wake-up: turn state, session reservations and the queue.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{
    Agent, ProjectId, Session, SessionId, Task, TaskId, TurnState, WakeChannel, WakeTrigger,
};
use crate::store::wake_queue::{RECENT_BUILD_PUSH, counted_build};
use crate::store::{
    OrphanAdoption, PendingWake, Reservation, StoreError, StoreResult, TurnReportOutcome,
};

use super::SqliteStore;
use super::common::{agent_from, opt_uuid, parse_text, session_from, task_from, ts, uuid_of};

impl SqliteStore {
    pub(super) async fn release_stuck_turn(
        &self,
        session: SessionId,
        quiet_since: OffsetDateTime,
        own_quiet_since: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET turn_state = 'idle', turn_state_at = ?3, turn_reported_at = ?3
              WHERE scope_id = ?1 AND id = ?2 AND turn_state = 'busy'
                AND ((turn_state_at <= ?4 AND last_tool_call_at <= ?4)
                  OR (turn_state_at <= ?5 AND turn_reported_at <= ?5
                      AND NOT EXISTS (SELECT 1 FROM delegations d
                                       WHERE d.scope_id = ?1 AND d.session_id = ?2
                                         AND d.status = 'active' AND d.output_path IS NULL)))",
        )
        .bind(self.db.scope())
        .bind(session.to_string())
        .bind(ts::enc(now))
        .bind(ts::enc(quiet_since))
        .bind(ts::enc(own_quiet_since))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn adopt_orphaned(&self, a: &OrphanAdoption) -> StoreResult<Vec<TaskId>> {
        let in_scope = self.db.scope();
        let (from, to) = (a.from.to_string(), a.to.to_string());
        let live = ts::enc(a.live_since);
        let mut tx = self.db.write().await?;
        let agent: Option<String> = sqlx::query_scalar(
            "SELECT agent_id FROM sessions
              WHERE scope_id = ?1 AND id = ?2 AND last_heartbeat_at >= ?3
                AND NOT EXISTS (SELECT 1 FROM sessions o
                                 WHERE o.scope_id = ?1 AND o.id = ?4
                                   AND o.last_heartbeat_at >= ?3)",
        )
        .bind(in_scope)
        .bind(&to)
        .bind(&live)
        .bind(&from)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(agent) = agent.filter(|_| a.from != a.to) else {
            tx.rollback().await?;
            return Ok(Vec::new());
        };
        let moved: Vec<String> = sqlx::query_scalar(
            "UPDATE tasks SET owner_session_id = ?3, version = version + 1, updated_at = ?4
              WHERE scope_id = ?1 AND owner_session_id = ?2 AND owner_agent_id = ?5
                AND status IN ('planning', 'claimed', 'blocked', 'review')
             RETURNING id",
        )
        .bind(in_scope)
        .bind(&from)
        .bind(&to)
        .bind(ts::enc(a.now))
        .bind(&agent)
        .fetch_all(&mut *tx)
        .await?;
        let listed = serde_json::to_string(&moved).expect("strings serialize");
        // The moved tasks' deferred wakes follow them; one the live session already has for
        // the same task is kept and the old one dropped.
        sqlx::query(
            "UPDATE pending_wakes SET session_id = ?3
              WHERE scope_id = ?1 AND session_id = ?2
                AND task_id IN (SELECT value FROM json_each(?4))
                AND NOT EXISTS (SELECT 1 FROM pending_wakes o
                                 WHERE o.scope_id = ?1 AND o.session_id = ?3
                                   AND o.task_id = pending_wakes.task_id)",
        )
        .bind(in_scope)
        .bind(&from)
        .bind(&to)
        .bind(&listed)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM pending_wakes
              WHERE scope_id = ?1 AND session_id = ?2
                AND task_id IN (SELECT value FROM json_each(?3))",
        )
        .bind(in_scope)
        .bind(&from)
        .bind(&listed)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        moved.iter().map(|id| uuid_of(id)).collect()
    }

    pub(super) async fn reserve_session_steer(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let reserved = sqlx::query(
            "UPDATE sessions SET steer_until = ?3
              WHERE scope_id = ?1 AND id = ?2
                AND turn_state = 'busy' AND wake_channel IN (?4, ?5)
                AND last_heartbeat_at >= ?6
                AND (steer_until IS NULL OR steer_until <= ?7)",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(ts::enc(until))
        .bind(WakeChannel::CodexAppServer.as_str())
        .bind(WakeChannel::OpencodeApi.as_str())
        .bind(ts::enc(live_since))
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(reserved)
    }

    pub(super) async fn clear_session_steer(&self, session: SessionId) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let cleared = sqlx::query(
            "UPDATE sessions SET steer_until = NULL
              WHERE scope_id = ?1 AND id = ?2 AND steer_until IS NOT NULL",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(cleared)
    }

    pub(super) async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<TurnReportOutcome> {
        let in_scope = self.db.scope();
        // SQLite timestamps are encoded at microsecond precision. Compare and bind the same
        // normalized value so nanosecond client reports can match their persisted copy.
        let reported_at = reported_at.map(|at| ts::dec(&ts::enc(at))).transpose()?;
        // Heartbeats often repeat the exact same turn report. If the committed row already
        // has this state and an equal or newer client timestamp, the guarded update below
        // cannot change it. Read-only reports can return here without waiting for SQLite's
        // single writer lock. A concurrent report after this snapshot is ordered after this
        // no-op; an equal-time state change already committed is observed and still applies.
        if let (Some(state), Some(reported_at)) = (state, reported_at) {
            let row = sqlx::query(
                "SELECT turn_state, turn_reported_at, wake_task_id, wake_until, wake_channel
                   FROM sessions WHERE scope_id = ?1 AND id = ?2",
            )
            .bind(in_scope)
            .bind(session.to_string())
            .fetch_optional(&mut *self.db.read().await?)
            .await?
            .ok_or(StoreError::NotFound("session"))?;
            let current_state: &str = row.try_get("turn_state")?;
            let current_reported_at: Option<&str> = row.try_get("turn_reported_at")?;
            let current_task: Option<&str> = row.try_get("wake_task_id")?;
            let current_until: Option<&str> = row.try_get("wake_until")?;
            let current_channel: &str = row.try_get("wake_channel")?;
            let current_reported_at = current_reported_at.map(ts::dec).transpose()?;
            let report_is_duplicate_or_stale =
                current_reported_at.is_some_and(|current| current >= reported_at);
            let channel_unchanged =
                channel.is_none_or(|channel| channel.as_str() == current_channel);
            let clears_taskless_busy_reservation = state == TurnState::Busy
                && current_reported_at == Some(reported_at)
                && current_until.is_some()
                && current_task.is_none();
            if current_state == state.as_str()
                && report_is_duplicate_or_stale
                && channel_unchanged
                && !clears_taskless_busy_reservation
            {
                return Ok(TurnReportOutcome::default());
            }
        }
        let mut tx = self.db.write().await?;
        let row = sqlx::query(
            "SELECT wake_task_id, wake_until, turn_state, turn_state_at FROM sessions WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("session"))?;
        let task: Option<&str> = row.try_get("wake_task_id")?;
        let until: Option<&str> = row.try_get("wake_until")?;
        let previous_state: &str = row.try_get("turn_state")?;
        let previous_state_at: Option<&str> = row.try_get("turn_state_at")?;
        let previous_state_at = previous_state_at.map(ts::dec).transpose()?;
        if let Some(channel) = channel {
            sqlx::query("UPDATE sessions SET wake_channel = ?2 WHERE scope_id = ?1 AND id = ?3")
                .bind(in_scope)
                .bind(channel.as_str())
                .bind(session.to_string())
                .execute(&mut *tx)
                .await?;
        }
        let mut cleared = false;
        let mut busy_since = None;
        if let Some(state) = state {
            let busy = state == TurnState::Busy && until.is_some() && task.is_none();
            let reported_at = reported_at.map(ts::enc);
            // The guard is the rule: a report older than the stored one changes nothing.
            let applied = sqlx::query(
                "UPDATE sessions
                    SET turn_state_at = CASE WHEN ?2 <> turn_state THEN ?3 ELSE turn_state_at END,
                        turn_state = ?4,
                        turn_reported_at = COALESCE(?5, turn_reported_at),
                        wake_until = CASE WHEN ?6 THEN NULL ELSE wake_until END
                  WHERE scope_id = ?1 AND id = ?7
                    AND (?8 IS NULL OR turn_reported_at IS NULL OR turn_reported_at <= ?9)",
            )
            .bind(in_scope)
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
            if applied && state == TurnState::Idle && previous_state == TurnState::Busy.as_str() {
                busy_since = previous_state_at;
            }
        }
        tx.commit().await?;
        Ok(TurnReportOutcome {
            cleared_reservation: cleared,
            busy_since,
        })
    }

    pub(super) async fn build_claims(
        &self,
        sessions: &[SessionId],
        project: Option<ProjectId>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, TaskId)>> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, (String, String)>(concat!(
            "SELECT t.owner_session_id, t.id FROM tasks t WHERE t.scope_id = ?1
               AND t.owner_session_id IN (SELECT value FROM json_each(?2))
               AND (?3 IS NULL OR t.project_id = ?3) AND ",
            counted_build!("?4", "?5")
        ))
        .bind(self.db.scope())
        .bind(serde_json::to_string(sessions).expect("session ids serialize"))
        .bind(project.map(|p| p.to_string()))
        .bind(ts::enc(now))
        .bind(ts::enc(now - RECENT_BUILD_PUSH))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|(s, t)| Ok((uuid_of(s)?, uuid_of(t)?)))
            .collect()
    }

    pub(super) async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        // One statement: SQLite takes the write lock before it evaluates the guard, so
        // concurrent reservers are serialised and exactly one sees the session free. The
        // same write lock orders it against claims and cancels: a new job's task must still
        // be routable by `list_queued`'s rule (sanctioned; open, or a lapsed claim; no other
        // live reservation; no unsatisfied blocker), so a stale snapshot cannot reserve for a
        // taken or gated task.
        let task = r.task.map(|t| t.to_string());
        let mut tx = self.db.write().await?;
        let done = sqlx::query(concat!(
            "UPDATE sessions
                SET wake_task_id = ?2, wake_until = ?3, last_woken_at = ?4
              WHERE scope_id = ?1 AND id = ?5
                AND wake_channel <> 'none'
                AND turn_state = 'idle' AND turn_state_at <= ?6
                AND last_heartbeat_at >= ?7
                AND (wake_until IS NULL OR wake_until <= ?8)
                AND (NOT ?9 OR ?16 > (
                        SELECT COUNT(*) FROM tasks t
                         WHERE t.scope_id = ?1 AND t.owner_session_id = sessions.id
                           AND ",
            counted_build!("?8", "?17"),
            " AND t.id NOT IN (
                               SELECT p.id FROM tasks c
                                 JOIN tasks p ON p.scope_id = ?1 AND p.id = c.parent_id
                                WHERE c.scope_id = ?1 AND c.id = ?2
                               UNION ALL
                               SELECT g.id FROM tasks c
                                 JOIN tasks p ON p.scope_id = ?1 AND p.id = c.parent_id
                                 JOIN tasks g ON g.scope_id = ?1 AND g.id = p.parent_id
                                WHERE c.scope_id = ?1 AND c.id = ?2)))
                AND (NOT ?10 OR ?11 IS NULL OR EXISTS (
                        SELECT 1 FROM tasks t
                         WHERE t.scope_id = ?1 AND t.id = ?12
                           AND (t.sanctioned = 1 OR ?13)
                           AND (t.status = 'open'
                                OR (t.status IN ('claimed', 'planning')
                                    AND t.lease_expires_at <= ?14))
                           AND NOT EXISTS (SELECT 1 FROM sessions o
                                            WHERE o.scope_id = ?1 AND o.wake_task_id = t.id
                                              AND o.wake_until > ?15
                                              AND o.id <> sessions.id)
                           AND NOT EXISTS (SELECT 1 FROM fleet_runs fr
                                            WHERE fr.scope_id = ?1 AND fr.task_id = t.id
                                              AND fr.status IN ('queued', 'claimed',
                                                                'preparing', 'running'))
                           AND ",
            claim_gate!("t"),
            " AND ",
            queue_has_work!("t"),
            "))"
        ))
        .bind(in_scope)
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
        .bind(r.allow_unsanctioned)
        .bind(ts::enc(r.now))
        .bind(ts::enc(r.now))
        .bind(i64::from(r.claim_cap.max(1)))
        .bind(ts::enc(r.now - RECENT_BUILD_PUSH))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn clear_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE scope_id = ?1 AND id = ?2 AND wake_until IS NOT NULL
                AND (wake_task_id IS NULL OR wake_task_id = ?3)",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(task.map(|t| t.to_string()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn renew_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET wake_until = MAX(wake_until, ?4)
              WHERE scope_id = ?1 AND id = ?2 AND wake_until > ?3 AND wake_task_id IS ?5",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(ts::enc(now))
        .bind(ts::enc(until))
        .bind(task.map(|t| t.to_string()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn clear_task_reservations(
        &self,
        task: TaskId,
    ) -> StoreResult<Vec<SessionId>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let mut ids = sqlx::query_scalar::<_, String>(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE scope_id = ?1 AND wake_task_id = ?2 RETURNING id",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|s| uuid_of(s))
        .collect::<StoreResult<Vec<SessionId>>>()?;
        tx.commit().await?;
        ids.sort_by_key(|s| s.as_uuid());
        Ok(ids)
    }

    pub(super) async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        let in_scope = self.db.scope();
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
        let expired = sqlx::query(
            "SELECT id, wake_task_id FROM sessions WHERE scope_id = ?1
                         AND wake_until <= ?2 ORDER BY id",
        )
        .bind(in_scope)
        .bind(&now)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|row| Ok((uuid_of(row.try_get("id")?)?, opt_uuid(row, "wake_task_id")?)))
        .collect::<StoreResult<Vec<_>>>()?;
        sqlx::query(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL WHERE scope_id = ?1
             AND wake_until <= ?2",
        )
        .bind(in_scope)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(expired)
    }

    pub(super) async fn wake_due_at(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        let in_scope = self.db.scope();
        // Every timestamp column holds fixed-width UTC text, so `MIN` orders it as time.
        let due: Option<String> = sqlx::query_scalar(
            "SELECT MIN(t) FROM (
                 SELECT receiver_until AS t FROM sessions
                  WHERE scope_id = ?1 AND receiver_id IS NOT NULL
                 UNION ALL
                 SELECT wake_until FROM sessions WHERE scope_id = ?1
                 UNION ALL
                 SELECT lease_expires_at FROM tasks
                  WHERE scope_id = ?1 AND sanctioned = 1
                    AND status IN ('claimed', 'planning') AND lease_expires_at > ?2)",
        )
        .bind(in_scope)
        .bind(ts::enc(now))
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        due.as_deref().map(ts::dec).transpose()
    }

    pub(super) async fn wake_candidates(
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
             FROM sessions s JOIN agents a ON a.scope_id = ?1 AND a.id = s.agent_id
             WHERE s.scope_id = ?1 AND s.last_heartbeat_at >= ?2
               AND s.turn_state = 'idle' AND s.turn_state_at <= ?3
               AND s.wake_channel <> 'none'
               AND (s.wake_until IS NULL OR s.wake_until <= ?4)
             ORDER BY s.last_woken_at NULLS FIRST, s.turn_state_at, s.id"
        );
        sqlx::query(sql)
            .bind(self.db.scope())
            .bind(ts::enc(live_since))
            .bind(ts::enc(idle_before))
            .bind(ts::enc(now))
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    pub(super) async fn wake_tick_due(&self, now: OffsetDateTime) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let now = ts::enc(now);
        // Each branch is the `WHERE` of the read or write it stands for.
        let due: i64 = sqlx::query_scalar(concat!(
            "SELECT EXISTS (SELECT 1 FROM sessions
                             WHERE scope_id = ?1 AND receiver_id IS NOT NULL
                               AND (receiver_until IS NULL OR receiver_until <= ?2))
                 OR EXISTS (SELECT 1 FROM sessions WHERE scope_id = ?1 AND wake_until <= ?2)
                 OR EXISTS (SELECT 1 FROM limit_continuations c JOIN limit_stops s
                             ON s.scope_id = c.scope_id AND s.id = c.stop_id
                             WHERE c.scope_id = ?1 AND c.due_at <= ?2
                               AND s.scope_id = ?1
                               AND c.cancelled_at IS NULL AND c.sent_at IS NULL)
                 OR EXISTS (SELECT 1 FROM pending_wakes p WHERE p.scope_id = ?1
                             AND NOT EXISTS (SELECT 1 FROM effects_queue q
                                              WHERE q.scope_id = ?1 AND q.scope_id=p.scope_id AND q.id=p.effect_id
                                                AND q.kind='pending_wake' AND q.state='dead'))
                 OR EXISTS (SELECT 1 FROM tasks
                             WHERE scope_id = ?1 AND sanctioned = 1
                               AND (status = 'open'
                                    OR (status IN ('claimed', 'planning')
                                        AND lease_expires_at <= ?2))
                               AND NOT EXISTS (SELECT 1 FROM sessions s
                                                WHERE s.scope_id = ?1
                                                  AND s.wake_task_id = tasks.id
                                                  AND s.wake_until > ?2)
                               AND ",
            claim_gate!(),
            " AND ",
            queue_has_work!(),
            ")"
        ))
        .bind(in_scope)
        .bind(&now)
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        Ok(due != 0)
    }

    pub(super) async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        let in_scope = self.db.scope();
        let now = ts::enc(now);
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
               WHERE scope_id = ?1 AND sanctioned = 1
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= ?2))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.scope_id = ?1 AND s.wake_task_id = tasks.id
                                    AND s.wake_until > ?3)
                 AND ",
            claim_gate!(),
            " AND ",
            queue_has_work!(),
            "
               ORDER BY ",
            priority_rank!(),
            " DESC,
                        COALESCE((SELECT MAX(e.created_at) FROM task_events e
                                   WHERE e.scope_id = ?1 AND e.task_id = tasks.id
                                     AND e.kind = 'queued'),
                                 tasks.lease_expires_at, tasks.created_at),
                        tasks.id"
        ))
        .bind(in_scope)
        .bind(&now)
        .bind(&now)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    pub(super) async fn defer_wake(&self, w: &PendingWake) -> StoreResult<bool> {
        self.defer_wake_keeping(w, &[]).await
    }

    pub(super) async fn defer_wake_keeping(
        &self,
        w: &PendingWake,
        keep: &[WakeTrigger],
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let inserted = defer_wake_in(&mut tx, self.db.scope(), w, keep).await?;
        tx.commit().await?;
        Ok(inserted)
    }

    pub(super) async fn defer_wakes(&self, rows: &[PendingWake]) -> StoreResult<Vec<bool>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let mut inserted = Vec::with_capacity(rows.len());
        for wake in rows {
            let session = wake.session.to_string();
            let task = wake.task.map(|t| t.to_string());
            let at = ts::enc(wake.at);
            let effect_id = uuid::Uuid::now_v7().to_string();
            let n = sqlx::query(
                "INSERT OR IGNORE INTO pending_wakes
                    (scope_id,session_id,task_id,trigger,from_agent_id,at,effect_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
            )
            .bind(in_scope)
            .bind(&session)
            .bind(&task)
            .bind(wake.trigger.as_str())
            .bind(wake.from.map(|a| a.to_string()))
            .bind(&at)
            .bind(&effect_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if !n {
                sqlx::query(
                    "UPDATE pending_wakes
                    SET trigger=?4, from_agent_id=?5, at=?6
                  WHERE scope_id=?1 AND session_id=?2 AND task_id IS ?3",
                )
                .bind(in_scope)
                .bind(&session)
                .bind(&task)
                .bind(wake.trigger.as_str())
                .bind(wake.from.map(|a| a.to_string()))
                .bind(&at)
                .execute(&mut *tx)
                .await?;
            }
            let effect_id: String = sqlx::query_scalar(
                "SELECT effect_id FROM pending_wakes
                  WHERE scope_id=?1 AND session_id=?2 AND task_id IS ?3",
            )
            .bind(in_scope)
            .bind(&session)
            .bind(&task)
            .fetch_one(&mut *tx)
            .await?;
            let key = format!(
                "session:{}:task:{}",
                wake.session,
                wake.task
                    .map_or_else(|| "inbox".to_owned(), |t| t.to_string())
            );
            sqlx::query(
                "INSERT INTO effects_queue
                    (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,
                     next_attempt_at,created_at,updated_at)
                 VALUES (?1,?2,'pending_wake',?3,?4,'pending',0,8,?5,?5,?5)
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
            .bind(in_scope)
            .bind(&effect_id)
            .bind(&key)
            .bind(format!("pending_wakes:{key}"))
            .bind(&at)
            .execute(&mut *tx)
            .await?;
            let queue_id: String = sqlx::query_scalar(
                "SELECT id FROM effects_queue WHERE scope_id=?1 AND kind='pending_wake' AND effect_key=?2",
            )
            .bind(in_scope)
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query("UPDATE pending_wakes SET effect_id=?4 WHERE scope_id=?1 AND session_id=?2 AND task_id IS ?3")
                .bind(in_scope).bind(&session).bind(&task).bind(queue_id)
                .execute(&mut *tx).await?;
            inserted.push(n);
        }
        tx.commit().await?;
        Ok(inserted)
    }

    pub(super) async fn pending_wakes(
        &self,
        session: Option<SessionId>,
    ) -> StoreResult<Vec<PendingWake>> {
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT session_id, task_id, trigger, from_agent_id, at FROM pending_wakes
              WHERE scope_id = ?1 AND (?2 IS NULL OR session_id = ?3)
              ORDER BY at, session_id, task_id",
        )
        .bind(in_scope)
        .bind(session.map(|s| s.to_string()))
        .bind(session.map(|s| s.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(PendingWake {
                session: uuid_of(row.try_get("session_id")?)?,
                task: opt_uuid(row, "task_id")?,
                trigger: parse_text(row.try_get("trigger")?)?,
                from: opt_uuid(row, "from_agent_id")?,
                at: ts::dec(&row.try_get::<String, _>("at")?)?,
            })
        })
        .collect()
    }

    pub(super) async fn claim_pending_wake_effects(
        &self,
        session: SessionId,
        claim: crate::store::EffectClaim,
    ) -> StoreResult<Vec<crate::store::PendingWakeEffect>> {
        use crate::store::PendingWakeEffect;

        if claim.lease <= time::Duration::ZERO || claim.limit == 0 {
            return Err(crate::store::StoreError::Conflict(
                "effect lease and claim limit must be positive".into(),
            ));
        }
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE effects_queue SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=?3
              WHERE scope_id=?1 AND kind='pending_wake' AND state='leased'
                AND lease_until<=?2 AND attempts>=max_attempts
                AND effect_key LIKE ?4",
        )
        .bind(in_scope)
        .bind(ts::enc(claim.now))
        .bind(ts::enc(claim.now))
        .bind(format!("session:{}:%", session))
        .execute(&mut *tx)
        .await?;
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT q.id FROM pending_wakes p JOIN effects_queue q
                ON q.scope_id=p.scope_id AND q.id=p.effect_id
              WHERE p.scope_id=?1 AND q.scope_id=?1 AND p.session_id=?2 AND q.kind='pending_wake'
                AND q.state IN ('pending','leased') AND q.next_attempt_at<=?3
                AND (q.lease_until IS NULL OR q.lease_until<=?3) AND q.attempts<q.max_attempts
              ORDER BY p.at,p.task_id LIMIT ?4",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(ts::enc(claim.now))
        .bind(i64::from(claim.limit))
        .fetch_all(&mut *tx)
        .await?;
        let mut claimed = Vec::with_capacity(ids.len());
        for id in ids {
            let token = uuid::Uuid::now_v7();
            let row = sqlx::query(
                "UPDATE effects_queue SET state='leased',attempts=attempts+1,
                    lease_token=?3,lease_until=?4,updated_at=?5
                  WHERE scope_id=?1 AND id=?2 AND kind='pending_wake'
                    AND state IN ('pending','leased')
                    AND (lease_until IS NULL OR lease_until<=?5)
                    AND next_attempt_at<=?5 AND attempts<max_attempts
                  RETURNING lease_until,attempts,max_attempts",
            )
            .bind(in_scope)
            .bind(&id)
            .bind(token.to_string())
            .bind(ts::enc(claim.now + claim.lease))
            .bind(ts::enc(claim.now))
            .fetch_optional(&mut *tx)
            .await?;
            let Some(queue) = row else { continue };
            let row = sqlx::query(
                "SELECT session_id,task_id,trigger,from_agent_id,at FROM pending_wakes
                  WHERE scope_id=?1 AND effect_id=?2",
            )
            .bind(in_scope)
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(row) = row else {
                sqlx::query("UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,updated_at=?3 WHERE scope_id=?1 AND id=?2 AND lease_token=?4")
                    .bind(in_scope).bind(&id).bind(ts::enc(claim.now)).bind(token.to_string()).execute(&mut *tx).await?;
                continue;
            };
            let lease_until = ts::dec(queue.try_get("lease_until")?)?;
            let lease_token = token;
            claimed.push(PendingWakeEffect {
                wake: PendingWake {
                    session: uuid_of(row.try_get("session_id")?)?,
                    task: opt_uuid(&row, "task_id")?,
                    trigger: parse_text(row.try_get("trigger")?)?,
                    from: opt_uuid(&row, "from_agent_id")?,
                    at: ts::dec(row.try_get("at")?)?,
                },
                effect_id: uuid::Uuid::parse_str(&id)
                    .map_err(|e| crate::store::StoreError::Corrupt(e.to_string()))?,
                lease_token,
                lease_until,
                attempts: queue.try_get("attempts")?,
                max_attempts: queue.try_get("max_attempts")?,
            });
        }
        tx.commit().await?;
        Ok(claimed)
    }

    pub(super) async fn settle_pending_wake_effect(
        &self,
        settlement: &crate::store::PendingWakeEffectSettlement,
    ) -> StoreResult<bool> {
        use crate::store::PendingWakeEffectOutcome;

        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let current: Option<String> = sqlx::query_scalar(
            "SELECT p.at FROM effects_queue q JOIN pending_wakes p
                ON p.scope_id=q.scope_id AND p.effect_id=q.id
              WHERE q.scope_id=?1 AND p.scope_id=?1 AND q.id=?2 AND q.kind='pending_wake'
                AND q.state='leased' AND q.lease_token=?3 AND q.lease_until>?4",
        )
        .bind(in_scope)
        .bind(settlement.effect_id.to_string())
        .bind(settlement.lease_token.to_string())
        .bind(ts::enc(settlement.now))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.rollback().await?;
            return Ok(false);
        };
        let current = ts::dec(&current)?;
        if current != settlement.generation_at {
            sqlx::query("UPDATE effects_queue SET state='pending',attempts=0,next_attempt_at=?4,lease_token=NULL,lease_until=NULL,last_error_class=NULL,updated_at=?4 WHERE scope_id=?1 AND id=?2 AND state='leased' AND lease_token=?3")
                .bind(in_scope).bind(settlement.effect_id.to_string()).bind(settlement.lease_token.to_string()).bind(ts::enc(settlement.now)).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(false);
        }
        match &settlement.outcome {
            PendingWakeEffectOutcome::Complete => {
                let n = sqlx::query("UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,updated_at=?4 WHERE scope_id=?1 AND id=?2 AND state='leased' AND lease_token=?3 AND lease_until>?4")
                    .bind(in_scope).bind(settlement.effect_id.to_string()).bind(settlement.lease_token.to_string()).bind(ts::enc(settlement.now)).execute(&mut *tx).await?.rows_affected();
                if n != 1 {
                    tx.rollback().await?;
                    return Ok(false);
                }
                sqlx::query(
                    "DELETE FROM pending_wakes WHERE scope_id=?1 AND effect_id=?2 AND at=?3",
                )
                .bind(in_scope)
                .bind(settlement.effect_id.to_string())
                .bind(ts::enc(settlement.generation_at))
                .execute(&mut *tx)
                .await?;
            }
            PendingWakeEffectOutcome::Hold { next_attempt_at } => {
                sqlx::query("UPDATE effects_queue SET state='pending',attempts=MAX(0,attempts-1),next_attempt_at=?4,lease_token=NULL,lease_until=NULL,updated_at=?5 WHERE scope_id=?1 AND id=?2 AND state='leased' AND lease_token=?3 AND lease_until>?5")
                    .bind(in_scope).bind(settlement.effect_id.to_string()).bind(settlement.lease_token.to_string()).bind(ts::enc(*next_attempt_at)).bind(ts::enc(settlement.now)).execute(&mut *tx).await?;
            }
            PendingWakeEffectOutcome::Retry {
                next_attempt_at,
                error_class,
            } => {
                sqlx::query("UPDATE effects_queue SET state=CASE WHEN attempts>=max_attempts THEN 'dead' ELSE 'pending' END,next_attempt_at=?4,lease_token=NULL,lease_until=NULL,last_error_class=?5,updated_at=?6 WHERE scope_id=?1 AND id=?2 AND state='leased' AND lease_token=?3 AND lease_until>?6")
                    .bind(in_scope).bind(settlement.effect_id.to_string()).bind(settlement.lease_token.to_string()).bind(ts::enc(*next_attempt_at)).bind(error_class).bind(ts::enc(settlement.now)).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn drop_pending_wake(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,
                    updated_at=(SELECT at FROM pending_wakes
                                 WHERE scope_id=?1 AND session_id=?2 AND task_id IS ?3)
              WHERE scope_id=?1 AND kind='pending_wake'
                AND id=(SELECT effect_id FROM pending_wakes
                          WHERE scope_id=?1 AND session_id=?2 AND task_id IS ?3)",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(task.map(|t| t.to_string()))
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query(
            "DELETE FROM pending_wakes WHERE scope_id = ?1 AND session_id = ?2 AND task_id IS ?3",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .bind(task.map(|t| t.to_string()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn drop_task_pending_wakes(
        &self,
        task: TaskId,
        trigger: WakeTrigger,
    ) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,
                    updated_at=(SELECT MAX(at) FROM pending_wakes WHERE scope_id=?1 AND task_id=?2 AND trigger=?3)
              WHERE scope_id=?1 AND kind='pending_wake'
                AND id IN (SELECT effect_id FROM pending_wakes
                            WHERE scope_id=?1 AND task_id=?2 AND trigger=?3)",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .bind(trigger.as_str())
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query(
            "DELETE FROM pending_wakes WHERE scope_id = ?1 AND task_id = ?2 AND trigger = ?3",
        )
        .bind(in_scope)
        .bind(task.to_string())
        .bind(trigger.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }
}

/// `Store::defer_wake_keeping` inside the caller's transaction.
pub(super) async fn defer_wake_in(
    tx: &mut sqlx::SqliteConnection,
    in_scope: &str,
    w: &PendingWake,
    keep: &[WakeTrigger],
) -> StoreResult<bool> {
    let kept = serde_json::to_string(&keep.iter().map(|t| t.as_str()).collect::<Vec<_>>())
        .expect("strings serialize");
    let from = w.from.map(|a| a.to_string());
    let task = w.task.map(|t| t.to_string());
    let effect_id = uuid::Uuid::now_v7().to_string();
    let inserted = sqlx::query(
        "INSERT INTO pending_wakes (scope_id, session_id, task_id, trigger, from_agent_id, at, effect_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO NOTHING",
    )
    .bind(in_scope)
    .bind(w.session.to_string())
    .bind(&task)
    .bind(w.trigger.as_str())
    .bind(&from)
    .bind(ts::enc(w.at))
    .bind(&effect_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !inserted {
        sqlx::query(
            "UPDATE pending_wakes SET trigger = ?2, from_agent_id = ?3, at = ?4
              WHERE scope_id = ?1 AND session_id = ?5 AND task_id IS ?6
                AND trigger NOT IN (SELECT value FROM json_each(?7))",
        )
        .bind(in_scope)
        .bind(w.trigger.as_str())
        .bind(&from)
        .bind(ts::enc(w.at))
        .bind(w.session.to_string())
        .bind(&task)
        .bind(&kept)
        .execute(&mut *tx)
        .await?;
    }
    let effect_id: String = sqlx::query_scalar(
        "SELECT effect_id FROM pending_wakes
          WHERE scope_id=?1 AND session_id=?2 AND task_id IS ?3",
    )
    .bind(in_scope)
    .bind(w.session.to_string())
    .bind(&task)
    .fetch_one(&mut *tx)
    .await?;
    let key = format!(
        "session:{}:task:{}",
        w.session,
        w.task.map_or_else(|| "inbox".to_owned(), |t| t.to_string())
    );
    sqlx::query(
        "INSERT INTO effects_queue
            (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,
             next_attempt_at,created_at,updated_at)
         VALUES (?1,?2,'pending_wake',?3,?4,'pending',0,8,?5,?5,?5)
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
    .bind(in_scope)
    .bind(&effect_id)
    .bind(&key)
    .bind(format!("pending_wakes:{key}"))
    .bind(ts::enc(w.at))
    .execute(&mut *tx)
    .await?;
    let queue_id: String = sqlx::query_scalar(
        "SELECT id FROM effects_queue WHERE scope_id=?1 AND kind='pending_wake' AND effect_key=?2",
    )
    .bind(in_scope)
    .bind(&key)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE pending_wakes SET effect_id=?4 WHERE scope_id=?1 AND session_id=?2 AND task_id IS ?3")
        .bind(in_scope).bind(w.session.to_string()).bind(&task).bind(queue_id)
        .execute(&mut *tx).await?;
    Ok(inserted)
}
