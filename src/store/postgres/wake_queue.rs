//! Wake-up: turn state, session reservations and the queue.

use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{
    Agent, ProjectId, Session, SessionId, Task, TaskId, TurnState, WakeChannel, WakeTrigger,
};
use crate::store::wake_queue::{RECENT_BUILD_PUSH, counted_build};
use crate::store::{
    EffectClaim, OrphanAdoption, PendingWake, PendingWakeEffect, PendingWakeEffectOutcome,
    PendingWakeEffectSettlement, Reservation, StoreError, StoreResult, TurnReportOutcome,
};

use super::PostgresStore;
use super::common::{agent_from, begin, parse_text, session_from, task_from, task_lock};

impl PostgresStore {
    pub(super) async fn release_stuck_turn(
        &self,
        session: SessionId,
        quiet_since: OffsetDateTime,
        own_quiet_since: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET turn_state = 'idle', turn_state_at = $2, turn_reported_at = $2
              WHERE id = $1 AND turn_state = 'busy'
                AND ((turn_state_at <= $3 AND last_tool_call_at <= $3)
                  OR (turn_state_at <= $4 AND turn_reported_at <= $4
                      AND NOT EXISTS (SELECT 1 FROM delegations d
                                       WHERE d.session_id = $1 AND d.status = 'active'
                                         AND d.output_path IS NULL)))",
        )
        .bind(session.as_uuid())
        .bind(now)
        .bind(quiet_since)
        .bind(own_quiet_since)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(done)
    }

    pub(super) async fn adopt_orphaned(&self, a: &OrphanAdoption) -> StoreResult<Vec<TaskId>> {
        if a.from == a.to {
            return Ok(Vec::new());
        }
        let (from, to) = (a.from.as_uuid(), a.to.as_uuid());
        let mut tx = begin(&self.db).await?;
        task_lock(&mut tx).await?;
        // The ended session's row is locked through the move: a heartbeat of it waits for
        // this commit, and one committed before is seen here.
        let from_beat: Option<OffsetDateTime> =
            sqlx::query_scalar("SELECT last_heartbeat_at FROM sessions WHERE id = $1 FOR UPDATE")
                .bind(from)
                .fetch_optional(&mut *tx)
                .await?;
        let agent: Option<Uuid> = if from_beat.is_some_and(|at| at >= a.live_since) {
            None
        } else {
            sqlx::query_scalar(
                "SELECT agent_id FROM sessions WHERE id = $1 AND last_heartbeat_at >= $2",
            )
            .bind(to)
            .bind(a.live_since)
            .fetch_optional(&mut *tx)
            .await?
        };
        let Some(agent) = agent else {
            tx.rollback().await?;
            return Ok(Vec::new());
        };
        let moved: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE tasks SET owner_session_id = $2, version = version + 1, updated_at = $3
              WHERE owner_session_id = $1 AND owner_agent_id = $4
                AND status IN ('planning', 'claimed', 'blocked', 'review')
             RETURNING id",
        )
        .bind(from)
        .bind(to)
        .bind(a.now)
        .bind(agent)
        .fetch_all(&mut *tx)
        .await?;
        // The moved tasks' deferred wakes follow them; one the live session already has for
        // the same task is kept and the old one dropped.
        sqlx::query(
            "UPDATE pending_wakes p SET session_id = $2
              WHERE p.session_id = $1 AND p.task_id = ANY($3)
                AND NOT EXISTS (SELECT 1 FROM pending_wakes o
                                 WHERE o.session_id = $2 AND o.task_id = p.task_id)",
        )
        .bind(from)
        .bind(to)
        .bind(&moved)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM pending_wakes WHERE session_id = $1 AND task_id = ANY($2)")
            .bind(from)
            .bind(&moved)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(moved.into_iter().map(TaskId::from).collect())
    }

    pub(super) async fn reserve_session_steer(
        &self,
        session: SessionId,
        now: OffsetDateTime,
        live_since: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let reserved = sqlx::query(
            "UPDATE sessions SET steer_until = $3
              WHERE id = $1 AND turn_state = 'busy' AND wake_channel IN ($4, $5)
                AND last_heartbeat_at >= $6
                AND (steer_until IS NULL OR steer_until <= $2)",
        )
        .bind(session.as_uuid())
        .bind(now)
        .bind(until)
        .bind(WakeChannel::CodexAppServer.as_str())
        .bind(WakeChannel::OpencodeApi.as_str())
        .bind(live_since)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(reserved)
    }

    pub(super) async fn clear_session_steer(&self, session: SessionId) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let cleared = sqlx::query(
            "UPDATE sessions SET steer_until = NULL WHERE id = $1 AND steer_until IS NOT NULL",
        )
        .bind(session.as_uuid())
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
        // One statement: the locked row read and both writes (the channel always applies;
        // the turn only when not older than the stored report, which is the guard). Each
        // round trip counts here, since bridges and hooks report turns all the time.
        let mut tx = begin(&self.db).await?;
        let result: Option<(bool, bool, Option<OffsetDateTime>)> = sqlx::query_as(
            "WITH old AS (
                 SELECT id, turn_state, turn_state_at, turn_reported_at, wake_until,
                        ($1::text IS NOT NULL
                         AND ($3::timestamptz IS NULL OR turn_reported_at IS NULL
                              OR turn_reported_at <= $3)) AS applies,
                        ($1::text = 'busy' AND wake_until IS NOT NULL
                         AND wake_task_id IS NULL) AS busy
                   FROM sessions WHERE id = $5 FOR UPDATE
             )
             UPDATE sessions s
                SET wake_channel = COALESCE($4::text, s.wake_channel),
                    turn_state_at = CASE WHEN old.applies AND $1::text <> old.turn_state
                                         THEN $2 ELSE old.turn_state_at END,
                    turn_state = CASE WHEN old.applies THEN $1::text ELSE old.turn_state END,
                    turn_reported_at = CASE WHEN old.applies
                                            THEN COALESCE($3::timestamptz, old.turn_reported_at)
                                            ELSE old.turn_reported_at END,
                    wake_until = CASE WHEN old.applies AND old.busy
                                      THEN NULL ELSE old.wake_until END
               FROM old
              WHERE s.id = old.id
          RETURNING old.applies AND old.busy, old.applies AND old.turn_state = 'busy', old.turn_state_at",
        )
        .bind(state.map(|s| s.as_str()))
        .bind(now)
        .bind(reported_at)
        .bind(channel.map(|c| c.as_str()))
        .bind(session.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let (cleared, was_busy, busy_since) = result.ok_or(StoreError::NotFound("session"))?;
        tx.commit().await?;
        Ok(TurnReportOutcome {
            cleared_reservation: cleared,
            busy_since: (state == Some(TurnState::Idle) && was_busy)
                .then_some(busy_since)
                .flatten(),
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
        let ids: Vec<_> = sessions.iter().map(|s| s.as_uuid()).collect();
        let rows = sqlx::query_as::<_, (Uuid, Uuid)>(concat!(
            "SELECT t.owner_session_id, t.id FROM tasks t WHERE t.owner_session_id = ANY($1)
               AND ($2::uuid IS NULL OR t.project_id = $2) AND ",
            counted_build!("$3", "$4")
        ))
        .bind(ids)
        .bind(project.map(|p| p.as_uuid()))
        .bind(now)
        .bind(now - RECENT_BUILD_PUSH)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(s, t)| (s.into(), t.into()))
            .collect())
    }

    pub(super) async fn reserve_session(&self, r: &Reservation) -> StoreResult<bool> {
        // The guarded UPDATE is the lock: a concurrent reserver waits on the row lock, then
        // re-checks the guard against the committed row and finds it reserved. A new job's
        // task must also still be routable by `list_queued`'s rule (sanctioned; open, or a
        // lapsed claim; no other live reservation; no unsatisfied blocker, read under
        // `TASK_LOCK`, which link writes hold too): under `TASK_LOCK`, its row is locked and
        // re-read first, so a claim or cancel either commits before (and the task is not
        // routable) or waits until this reservation commits (and then clears it).
        let mut tx = begin(&self.db).await?;
        if let (Some(task), true) = (r.task, r.new_job) {
            task_lock(&mut tx).await?;
            // The row lock first, in its own statement, so the check below reads a fleet run
            // a concurrent queue (which locks this row too) committed while it waited.
            sqlx::query("SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE")
                .bind(task.as_uuid())
                .execute(&mut *tx)
                .await?;
            let routable = sqlx::query_scalar::<_, i32>(concat!(
                "SELECT 1 FROM tasks t
                  WHERE t.id = $1
                    AND (t.sanctioned OR $4)
                    AND (t.status = 'open'
                         OR (t.status IN ('claimed', 'planning') AND t.lease_expires_at <= $2))
                    AND NOT EXISTS (SELECT 1 FROM sessions o
                                     WHERE o.wake_task_id = t.id AND o.wake_until > $2
                                       AND o.id <> $3)
                    AND NOT EXISTS (SELECT 1 FROM fleet_runs fr
                                     WHERE fr.task_id = t.id
                                       AND fr.status IN ('queued', 'claimed', 'preparing',
                                                         'running'))
                    AND ",
                claim_gate!("t"),
                " AND ",
                queue_has_work!("t"),
                "
                  FOR UPDATE OF t"
            ))
            .bind(task.as_uuid())
            .bind(r.now)
            .bind(r.session.as_uuid())
            .bind(r.allow_unsanctioned)
            .fetch_optional(&mut *tx)
            .await?
            .is_some();
            if !routable {
                return Ok(false);
            }
        }
        let done = sqlx::query(concat!(
            "UPDATE sessions
                SET wake_task_id = $1, wake_until = $2, last_woken_at = $3
              WHERE id = $4
                AND wake_channel <> 'none'
                AND turn_state = 'idle' AND turn_state_at <= $5
                AND last_heartbeat_at >= $6
                AND (wake_until IS NULL OR wake_until <= $3)
                AND (NOT $7 OR $8 > (
                        SELECT COUNT(*) FROM tasks t
                         WHERE t.owner_session_id = sessions.id
                           AND ",
            counted_build!("$3", "$9"),
            " AND t.id NOT IN (
                               SELECT p.id FROM tasks c JOIN tasks p ON p.id = c.parent_id
                                WHERE c.id = $1
                               UNION ALL
                               SELECT g.id FROM tasks c JOIN tasks p ON p.id = c.parent_id
                                 JOIN tasks g ON g.id = p.parent_id
                                WHERE c.id = $1)))"
        ))
        .bind(r.task.map(|t| t.as_uuid()))
        .bind(r.until)
        .bind(r.now)
        .bind(r.session.as_uuid())
        .bind(r.idle_before)
        .bind(r.live_since)
        .bind(r.new_job)
        .bind(i64::from(r.claim_cap.max(1)))
        .bind(r.now - RECENT_BUILD_PUSH)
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
        let mut tx = begin(&self.db).await?;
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

    pub(super) async fn renew_session_reservation(
        &self,
        session: SessionId,
        task: Option<TaskId>,
        now: OffsetDateTime,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE sessions SET wake_until = GREATEST(wake_until, $3)
              WHERE id = $1 AND wake_until > $2 AND wake_task_id IS NOT DISTINCT FROM $4",
        )
        .bind(session.as_uuid())
        .bind(now)
        .bind(until)
        .bind(task.map(|t| t.as_uuid()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn clear_task_reservations(
        &self,
        task: TaskId,
    ) -> StoreResult<Vec<SessionId>> {
        let mut tx = begin(&self.db).await?;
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

    pub(super) async fn expire_reservations(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<(SessionId, Option<TaskId>)>> {
        let mut tx = begin(&self.db).await?;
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
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    pub(super) async fn wake_due_at(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        Ok(sqlx::query_scalar(
            "SELECT MIN(t) FROM (
                 SELECT receiver_until AS t FROM sessions WHERE receiver_id IS NOT NULL
                 UNION ALL
                 SELECT wake_until FROM sessions
                 UNION ALL
                 SELECT lease_expires_at FROM tasks
                  WHERE sanctioned AND status IN ('claimed', 'planning')
                    AND lease_expires_at > $1) due",
        )
        .bind(now)
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn wake_tick_due(&self, now: OffsetDateTime) -> StoreResult<bool> {
        // Each branch is the `WHERE` of the read or write it stands for.
        Ok(sqlx::query_scalar(concat!(
            "SELECT EXISTS (SELECT 1 FROM sessions
                             WHERE receiver_id IS NOT NULL
                               AND (receiver_until IS NULL OR receiver_until <= $1))
                 OR EXISTS (SELECT 1 FROM sessions WHERE wake_until <= $1)
                 OR EXISTS (SELECT 1 FROM limit_continuations c JOIN limit_stops s ON s.id = c.stop_id
                             WHERE c.due_at <= $1 AND c.cancelled_at IS NULL AND c.sent_at IS NULL)
                 OR EXISTS (SELECT 1 FROM pending_wakes p
                             WHERE NOT EXISTS (SELECT 1 FROM effects_queue q
                                                WHERE q.scope_id=p.scope_id AND q.id=p.effect_id
                                                  AND q.kind='pending_wake' AND q.state='dead'))
                 OR EXISTS (SELECT 1 FROM tasks
                             WHERE sanctioned
                               AND (status = 'open'
                                    OR (status IN ('claimed', 'planning')
                                        AND lease_expires_at <= $1))
                               AND NOT EXISTS (SELECT 1 FROM sessions s
                                                WHERE s.wake_task_id = tasks.id
                                                  AND s.wake_until > $1)
                               AND ",
            claim_gate!(),
            " AND ",
            queue_has_work!(),
            ")"
        ))
        .bind(now)
        .fetch_one(&mut *self.db.read().await?)
        .await?)
    }

    pub(super) async fn list_queued(&self, now: OffsetDateTime) -> StoreResult<Vec<Task>> {
        sqlx::query(concat!(
            "SELECT ",
            task_cols!(),
            " FROM tasks
               WHERE sanctioned
                 AND (status = 'open'
                      OR (status IN ('claimed', 'planning') AND lease_expires_at <= $1))
                 AND NOT EXISTS (SELECT 1 FROM sessions s
                                  WHERE s.wake_task_id = tasks.id AND s.wake_until > $1)
                 AND ",
            claim_gate!(),
            " AND ",
            queue_has_work!(),
            "
               ORDER BY ",
            priority_rank!(),
            " DESC,
                        COALESCE((SELECT MAX(e.created_at) FROM task_events e
                                   WHERE e.task_id = tasks.id AND e.kind = 'queued'),
                                 tasks.lease_expires_at, tasks.created_at),
                        tasks.id"
        ))
        .bind(now)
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
        let mut tx = begin(&self.db).await?;
        let inserted = defer_wake_in(&mut tx, w, keep).await?;
        tx.commit().await?;
        Ok(inserted)
    }

    pub(super) async fn defer_wakes(&self, rows: &[PendingWake]) -> StoreResult<Vec<bool>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = begin(&self.db).await?;
        let mut inserted = Vec::with_capacity(rows.len());
        for wake in rows {
            let effect_id = Uuid::now_v7();
            let n = sqlx::query(
                "INSERT INTO pending_wakes
                    (session_id,task_id,trigger,from_agent_id,at,effect_id)
                 VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
            )
            .bind(wake.session.as_uuid())
            .bind(wake.task.map(|t| t.as_uuid()))
            .bind(wake.trigger.as_str())
            .bind(wake.from.map(|a| a.as_uuid()))
            .bind(wake.at)
            .bind(effect_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1;
            if !n {
                sqlx::query(
                    "UPDATE pending_wakes SET trigger=$3,from_agent_id=$4,at=$5
                      WHERE session_id=$1 AND task_id IS NOT DISTINCT FROM $2",
                )
                .bind(wake.session.as_uuid())
                .bind(wake.task.map(|t| t.as_uuid()))
                .bind(wake.trigger.as_str())
                .bind(wake.from.map(|a| a.as_uuid()))
                .bind(wake.at)
                .execute(&mut *tx)
                .await?;
            }
            let effect_id: Uuid = sqlx::query_scalar(
                "SELECT effect_id FROM pending_wakes
                  WHERE session_id=$1 AND task_id IS NOT DISTINCT FROM $2",
            )
            .bind(wake.session.as_uuid())
            .bind(wake.task.map(|t| t.as_uuid()))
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
                 VALUES (axl_current_scope(),$1,'pending_wake',$2,$3,'pending',0,8,$4,$4,$4)
                 ON CONFLICT (scope_id,kind,effect_key) DO UPDATE SET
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
            .bind(effect_id)
            .bind(&key)
            .bind(format!("pending_wakes:{key}"))
            .bind(wake.at)
            .execute(&mut *tx)
            .await?;
            let queue_id: Uuid = sqlx::query_scalar(
                "SELECT id FROM effects_queue WHERE scope_id=axl_current_scope() AND kind='pending_wake' AND effect_key=$1",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query("UPDATE pending_wakes SET effect_id=$3 WHERE session_id=$1 AND task_id IS NOT DISTINCT FROM $2")
                .bind(wake.session.as_uuid()).bind(wake.task.map(|t| t.as_uuid())).bind(queue_id)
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
        sqlx::query(
            "SELECT session_id, task_id, trigger, from_agent_id, at FROM pending_wakes
              WHERE $1::uuid IS NULL OR session_id = $1
              ORDER BY at, session_id, task_id",
        )
        .bind(session.map(|s| s.as_uuid()))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(PendingWake {
                session: row.try_get::<Uuid, _>("session_id")?.into(),
                task: row.try_get::<Option<Uuid>, _>("task_id")?.map(Into::into),
                trigger: parse_text(row.try_get("trigger")?)?,
                from: row
                    .try_get::<Option<Uuid>, _>("from_agent_id")?
                    .map(Into::into),
                at: row.try_get("at")?,
            })
        })
        .collect()
    }

    pub(super) async fn claim_pending_wake_effects(
        &self,
        session: SessionId,
        claim: EffectClaim,
    ) -> StoreResult<Vec<PendingWakeEffect>> {
        if claim.lease <= time::Duration::ZERO || claim.limit == 0 {
            return Err(StoreError::Conflict(
                "effect lease and claim limit must be positive".into(),
            ));
        }
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE effects_queue q SET state='dead',lease_token=NULL,lease_until=NULL,updated_at=$2
              WHERE q.scope_id=axl_current_scope() AND q.kind='pending_wake' AND q.state='leased'
                AND q.lease_until<=$1 AND q.attempts>=q.max_attempts
                AND q.effect_key LIKE $3",
        )
        .bind(claim.now)
        .bind(claim.now)
        .bind(format!("session:{}:%", session))
        .execute(&mut *tx)
        .await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT q.id FROM pending_wakes p JOIN effects_queue q
                ON q.scope_id=p.scope_id AND q.id=p.effect_id
              WHERE p.session_id=$1 AND q.kind='pending_wake'
                AND q.state IN ('pending','leased') AND q.next_attempt_at<=$2
                AND (q.lease_until IS NULL OR q.lease_until<=$2) AND q.attempts<q.max_attempts
              ORDER BY p.at,p.task_id LIMIT $3 FOR UPDATE OF q SKIP LOCKED",
        )
        .bind(session.as_uuid())
        .bind(claim.now)
        .bind(i64::from(claim.limit))
        .fetch_all(&mut *tx)
        .await?;
        let mut claimed = Vec::with_capacity(ids.len());
        for id in ids {
            let token = Uuid::now_v7();
            let queue = sqlx::query(
                "UPDATE effects_queue SET state='leased',attempts=attempts+1,
                    lease_token=$2,lease_until=$3,updated_at=$4
                  WHERE scope_id=axl_current_scope() AND id=$1 AND kind='pending_wake'
                    AND state IN ('pending','leased')
                    AND (lease_until IS NULL OR lease_until<=$4)
                    AND next_attempt_at<=$4 AND attempts<max_attempts
                  RETURNING lease_until,attempts,max_attempts",
            )
            .bind(id)
            .bind(token)
            .bind(claim.now + claim.lease)
            .bind(claim.now)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(queue) = queue else { continue };
            let row = sqlx::query(
                "SELECT session_id,task_id,trigger,from_agent_id,at FROM pending_wakes
                  WHERE effect_id=$1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(row) = row else {
                sqlx::query("UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,updated_at=$2 WHERE scope_id=axl_current_scope() AND id=$1 AND lease_token=$3")
                    .bind(id).bind(claim.now).bind(token).execute(&mut *tx).await?;
                continue;
            };
            claimed.push(PendingWakeEffect {
                wake: PendingWake {
                    session: row.try_get::<Uuid, _>("session_id")?.into(),
                    task: row.try_get::<Option<Uuid>, _>("task_id")?.map(Into::into),
                    trigger: parse_text(row.try_get("trigger")?)?,
                    from: row
                        .try_get::<Option<Uuid>, _>("from_agent_id")?
                        .map(Into::into),
                    at: row.try_get("at")?,
                },
                effect_id: id,
                lease_token: token,
                lease_until: queue.try_get("lease_until")?,
                attempts: queue.try_get("attempts")?,
                max_attempts: queue.try_get("max_attempts")?,
            });
        }
        tx.commit().await?;
        Ok(claimed)
    }

    pub(super) async fn settle_pending_wake_effect(
        &self,
        settlement: &PendingWakeEffectSettlement,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let current: Option<OffsetDateTime> = sqlx::query_scalar(
            "SELECT p.at FROM effects_queue q JOIN pending_wakes p
                ON p.scope_id=q.scope_id AND p.effect_id=q.id
              WHERE q.scope_id=axl_current_scope() AND q.id=$1 AND q.kind='pending_wake'
                AND q.state='leased' AND q.lease_token=$2 AND q.lease_until>$3",
        )
        .bind(settlement.effect_id)
        .bind(settlement.lease_token)
        .bind(settlement.now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.rollback().await?;
            return Ok(false);
        };
        if current != settlement.generation_at {
            sqlx::query("UPDATE effects_queue SET state='pending',attempts=0,next_attempt_at=$3,lease_token=NULL,lease_until=NULL,last_error_class=NULL,updated_at=$3 WHERE scope_id=axl_current_scope() AND id=$1 AND state='leased' AND lease_token=$2")
                .bind(settlement.effect_id).bind(settlement.lease_token).bind(settlement.now).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(false);
        }
        match &settlement.outcome {
            PendingWakeEffectOutcome::Complete => {
                let n = sqlx::query("UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,updated_at=$3 WHERE scope_id=axl_current_scope() AND id=$1 AND state='leased' AND lease_token=$2 AND lease_until>$3")
                    .bind(settlement.effect_id).bind(settlement.lease_token).bind(settlement.now).execute(&mut *tx).await?.rows_affected();
                if n != 1 {
                    tx.rollback().await?;
                    return Ok(false);
                }
                sqlx::query("DELETE FROM pending_wakes WHERE effect_id=$1 AND at=$2")
                    .bind(settlement.effect_id)
                    .bind(settlement.generation_at)
                    .execute(&mut *tx)
                    .await?;
            }
            PendingWakeEffectOutcome::Hold { next_attempt_at } => {
                sqlx::query("UPDATE effects_queue SET state='pending',attempts=GREATEST(0,attempts-1),next_attempt_at=$3,lease_token=NULL,lease_until=NULL,updated_at=$4 WHERE scope_id=axl_current_scope() AND id=$1 AND state='leased' AND lease_token=$2 AND lease_until>$4")
                    .bind(settlement.effect_id).bind(settlement.lease_token).bind(next_attempt_at).bind(settlement.now).execute(&mut *tx).await?;
            }
            PendingWakeEffectOutcome::Retry {
                next_attempt_at,
                error_class,
            } => {
                sqlx::query("UPDATE effects_queue SET state=CASE WHEN attempts>=max_attempts THEN 'dead' ELSE 'pending' END,next_attempt_at=$3,lease_token=NULL,lease_until=NULL,last_error_class=$4,updated_at=$5 WHERE scope_id=axl_current_scope() AND id=$1 AND state='leased' AND lease_token=$2 AND lease_until>$5")
                    .bind(settlement.effect_id).bind(settlement.lease_token).bind(next_attempt_at).bind(error_class).bind(settlement.now).execute(&mut *tx).await?;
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
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,
                    updated_at=(SELECT at FROM pending_wakes
                                 WHERE session_id=$1 AND task_id IS NOT DISTINCT FROM $2)
              WHERE scope_id=axl_current_scope() AND kind='pending_wake'
                AND id=(SELECT effect_id FROM pending_wakes
                          WHERE session_id=$1 AND task_id IS NOT DISTINCT FROM $2)",
        )
        .bind(session.as_uuid())
        .bind(task.map(|t| t.as_uuid()))
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query(
            "DELETE FROM pending_wakes WHERE session_id = $1 AND task_id IS NOT DISTINCT FROM $2",
        )
        .bind(session.as_uuid())
        .bind(task.map(|t| t.as_uuid()))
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
        sqlx::query(
            "UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,
                    updated_at=(SELECT MAX(at) FROM pending_wakes WHERE task_id=$1 AND trigger=$2)
              WHERE scope_id=axl_current_scope() AND kind='pending_wake'
                AND id IN (SELECT effect_id FROM pending_wakes WHERE task_id=$1 AND trigger=$2)",
        )
        .bind(task.as_uuid())
        .bind(trigger.as_str())
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query("DELETE FROM pending_wakes WHERE task_id = $1 AND trigger = $2")
            .bind(task.as_uuid())
            .bind(trigger.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }
}

/// `Store::defer_wake_keeping` inside the caller's transaction.
pub(super) async fn defer_wake_in(
    tx: &mut sqlx::PgConnection,
    w: &PendingWake,
    keep: &[WakeTrigger],
) -> StoreResult<bool> {
    let kept: Vec<&str> = keep.iter().map(|t| t.as_str()).collect();
    let from = w.from.map(|a| a.as_uuid());
    let task = w.task.map(|t| t.as_uuid());
    let effect_id = Uuid::now_v7();
    let inserted = sqlx::query(
        "INSERT INTO pending_wakes (session_id, task_id, trigger, from_agent_id, at, effect_id)
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
    )
    .bind(w.session.as_uuid())
    .bind(task)
    .bind(w.trigger.as_str())
    .bind(from)
    .bind(w.at)
    .bind(effect_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !inserted {
        sqlx::query(
            "UPDATE pending_wakes SET trigger = $1, from_agent_id = $2, at = $3
              WHERE session_id = $4 AND task_id IS NOT DISTINCT FROM $5
                AND NOT (trigger = ANY($6))",
        )
        .bind(w.trigger.as_str())
        .bind(from)
        .bind(w.at)
        .bind(w.session.as_uuid())
        .bind(task)
        .bind(&kept)
        .execute(&mut *tx)
        .await?;
    }
    let effect_id: Uuid = sqlx::query_scalar(
        "SELECT effect_id FROM pending_wakes
          WHERE session_id=$1 AND task_id IS NOT DISTINCT FROM $2",
    )
    .bind(w.session.as_uuid())
    .bind(task)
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
         VALUES (axl_current_scope(),$1,'pending_wake',$2,$3,'pending',0,8,$4,$4,$4)
         ON CONFLICT (scope_id,kind,effect_key) DO UPDATE SET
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
    .bind(effect_id)
    .bind(&key)
    .bind(format!("pending_wakes:{key}"))
    .bind(w.at)
    .execute(&mut *tx)
    .await?;
    let queue_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM effects_queue WHERE scope_id=axl_current_scope() AND kind='pending_wake' AND effect_key=$1",
    )
    .bind(&key)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE pending_wakes SET effect_id=$3 WHERE session_id=$1 AND task_id IS NOT DISTINCT FROM $2")
        .bind(w.session.as_uuid()).bind(task).bind(queue_id)
        .execute(&mut *tx).await?;
    Ok(inserted)
}
