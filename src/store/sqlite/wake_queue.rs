//! Wake-up: turn state, session reservations and the queue.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{Agent, Session, SessionId, Task, TaskId, TurnState, WakeChannel, WakeTrigger};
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
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET turn_state = 'idle', turn_state_at = ?3, turn_reported_at = ?3
              WHERE scope_id = ?1 AND id = ?2 AND turn_state = 'busy'
                AND turn_state_at <= ?4 AND last_tool_call_at <= ?4",
        )
        .bind(self.db.scope())
        .bind(session.to_string())
        .bind(ts::enc(now))
        .bind(ts::enc(quiet_since))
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
                AND (NOT ?9 OR NOT EXISTS (
                        SELECT 1 FROM tasks t
                         WHERE t.scope_id = ?1 AND t.owner_session_id = sessions.id
                           AND t.status IN ('planning', 'claimed')
                           AND t.lease_expires_at > ?8
                           AND t.id NOT IN (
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
                           AND ",
            blockers_clear!("t"),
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
                 OR EXISTS (SELECT 1 FROM pending_wakes WHERE scope_id = ?1)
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
            blockers_clear!(),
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
            blockers_clear!(),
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
        let kept = serde_json::to_string(&keep.iter().map(|t| t.as_str()).collect::<Vec<_>>())
            .expect("strings serialize");
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let from = w.from.map(|a| a.to_string());
        let task = w.task.map(|t| t.to_string());
        let inserted = sqlx::query(
            "INSERT INTO pending_wakes (scope_id, session_id, task_id, trigger, from_agent_id, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
        )
        .bind(in_scope)
        .bind(w.session.to_string())
        .bind(&task)
        .bind(w.trigger.as_str())
        .bind(&from)
        .bind(ts::enc(w.at))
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
        tx.commit().await?;
        Ok(inserted)
    }

    pub(super) async fn defer_wakes(&self, rows: &[PendingWake]) -> StoreResult<Vec<bool>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let listed: Vec<serde_json::Value> = rows
            .iter()
            .map(|w| {
                serde_json::json!({
                    "session": w.session.to_string(),
                    "task": w.task.map(|t| t.to_string()),
                    "trigger": w.trigger.as_str(),
                    "from": w.from.map(|a| a.to_string()),
                    "at": ts::enc(w.at),
                })
            })
            .collect();
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // As `defer_wake` row by row: insert the new keys, then replace the rest.
        let inserted: Vec<(String, Option<String>)> = sqlx::query_as(
            "INSERT INTO pending_wakes (scope_id, session_id, task_id, trigger, from_agent_id, at)
             SELECT ?1, json_extract(value, '$.session'), json_extract(value, '$.task'),
                    json_extract(value, '$.trigger'), json_extract(value, '$.from'),
                    json_extract(value, '$.at')
               FROM json_each(?2) WHERE true
             ON CONFLICT DO NOTHING RETURNING session_id, task_id",
        )
        .bind(in_scope)
        .bind(serde_json::Value::Array(listed.clone()).to_string())
        .fetch_all(&mut *tx)
        .await?;
        let new: Vec<bool> = rows
            .iter()
            .map(|w| {
                let key = (w.session.to_string(), w.task.map(|t| t.to_string()));
                inserted.contains(&key)
            })
            .collect();
        let rest: Vec<serde_json::Value> = listed
            .into_iter()
            .zip(&new)
            .filter(|(_, new)| !**new)
            .map(|(row, _)| row)
            .collect();
        if !rest.is_empty() {
            sqlx::query(
                "UPDATE pending_wakes
                    SET trigger = json_extract(j.value, '$.trigger'),
                        from_agent_id = json_extract(j.value, '$.from'),
                        at = json_extract(j.value, '$.at')
                   FROM json_each(?2) j
                  WHERE scope_id = ?1 AND session_id = json_extract(j.value, '$.session')
                    AND task_id IS json_extract(j.value, '$.task')",
            )
            .bind(in_scope)
            .bind(serde_json::Value::Array(rest).to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(new)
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
                at: ts::dec(row.try_get("at")?)?,
            })
        })
        .collect()
    }

    pub(super) async fn drop_pending_wake(
        &self,
        session: SessionId,
        task: Option<TaskId>,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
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
