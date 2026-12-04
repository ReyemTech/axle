//! Wake-up: turn state, session reservations and the queue.

use sqlx::Row;
use time::OffsetDateTime;

use crate::domain::{Agent, Session, SessionId, Task, TaskId, TurnState, WakeChannel, WakeTrigger};
use crate::store::{PendingWake, Reservation, StoreError, StoreResult};

use super::SqliteStore;
use super::common::{agent_from, opt_uuid, parse_text, session_from, task_from, ts, uuid_of};

impl SqliteStore {
    pub(super) async fn report_turn_at(
        &self,
        session: SessionId,
        state: Option<TurnState>,
        channel: Option<WakeChannel>,
        reported_at: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<SessionId>> {
        let mut tx = self.db.write().await?;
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

    pub(super) async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        // One statement: SQLite takes the write lock before it evaluates the guard, so
        // concurrent reservers are serialised and exactly one sees the session free. The
        // same write lock orders it against claims and cancels: a new job's task must still
        // be routable by `list_queued`'s rule (sanctioned; open, or a lapsed claim; no other
        // live reservation), so a stale snapshot cannot reserve for a taken task.
        let task = r.task.map(|t| t.to_string());
        let mut tx = self.db.write().await?;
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
                           AND (t.sanctioned = 1 OR ?)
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
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE id = ? AND wake_until IS NOT NULL
                AND (wake_task_id IS NULL OR wake_task_id = ?)",
        )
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
        let mut tx = self.db.write().await?;
        let mut ids = sqlx::query_scalar::<_, String>(
            "UPDATE sessions SET wake_task_id = NULL, wake_until = NULL
              WHERE wake_task_id = ? RETURNING id",
        )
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
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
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
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    pub(super) async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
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
               ORDER BY ",
            priority_rank!(),
            " DESC,
                        COALESCE((SELECT MAX(e.created_at) FROM task_events e
                                   WHERE e.task_id = tasks.id AND e.kind = 'queued'),
                                 tasks.lease_expires_at, tasks.created_at),
                        tasks.id"
        ))
        .bind(&now)
        .bind(&now)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(task_from)
        .collect()
    }

    pub(super) async fn defer_wake(&self, w: &PendingWake) -> StoreResult<bool> {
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
                "UPDATE pending_wakes SET trigger = ?, from_agent_id = ?, at = ?
                  WHERE session_id = ? AND task_id IS ?",
            )
            .bind(w.trigger.as_str())
            .bind(&from)
            .bind(ts::enc(w.at))
            .bind(w.session.to_string())
            .bind(&task)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(inserted)
    }

    pub(super) async fn pending_wakes(
        &self,
        session: Option<SessionId>,
    ) -> StoreResult<Vec<PendingWake>> {
        sqlx::query(
            "SELECT session_id, task_id, trigger, from_agent_id, at FROM pending_wakes
              WHERE ? IS NULL OR session_id = ?
              ORDER BY at, session_id, task_id",
        )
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
        let mut tx = self.db.write().await?;
        let done = sqlx::query("DELETE FROM pending_wakes WHERE session_id = ? AND task_id IS ?")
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
        let mut tx = self.db.write().await?;
        let done = sqlx::query("DELETE FROM pending_wakes WHERE task_id = ? AND trigger = ?")
            .bind(task.to_string())
            .bind(trigger.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }
}
