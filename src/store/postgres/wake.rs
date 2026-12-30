//! Wake-up: requests, per-project and server settings, and the wake log.

use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

use crate::domain::{
    AgentId, Message, ProjectId, ProjectWakeSettings, ServerSettings, SessionId, Task, TaskEvent,
    TokenId, WakeAttempt,
};
use crate::store::{
    AttemptQuery, ClaimReceiver, ReceiverClaim, ReceiverLease, RequestAdmission, RequestInsert,
    StoreError, StoreResult, WakeCapQuery, WakeCaps, to_u32,
};

use super::PostgresStore;
use super::common::{begin, live_task, opt_id, parse_text, task_from, task_lock, write_task_rows};
use sqlx::{Postgres, QueryBuilder};

fn attempt_from(row: &PgRow) -> StoreResult<WakeAttempt> {
    Ok(WakeAttempt {
        id: row.try_get("id")?,
        kind: parse_text(row.try_get("kind")?)?,
        trigger: parse_text(row.try_get("trigger")?)?,
        task_id: opt_id(row, "task_id")?,
        session_id: opt_id(row, "session_id")?,
        from_agent_id: opt_id(row, "from_agent_id")?,
        runner_id: row.try_get("runner_id")?,
        run_id: row.try_get("run_id")?,
        outcome: parse_text(row.try_get("outcome")?)?,
        detail: row.try_get("detail")?,
        pr_url: row.try_get("pr_url")?,
        at: row.try_get("created_at")?,
    })
}

async fn find_request_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    from: AgentId,
    project: ProjectId,
    dedupe_key: &str,
    since: OffsetDateTime,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
           WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)
             AND project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $2), $2)
             AND request_dedupe_key = $3
             AND created_at >= $4
           ORDER BY created_at DESC, id DESC LIMIT 1"
    ))
    .bind(from.as_uuid())
    .bind(project.as_uuid())
    .bind(dedupe_key)
    .bind(since)
    .fetch_optional(ex)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

async fn count_requests_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= $2",
    )
    .bind(from.as_uuid())
    .bind(since)
    .fetch_one(ex)
    .await?;
    to_u32(n)
}

async fn oldest_request_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<Option<OffsetDateTime>> {
    Ok(sqlx::query_scalar(
        "SELECT MIN(created_at) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= $2",
    )
    .bind(from.as_uuid())
    .bind(since)
    .fetch_one(ex)
    .await?)
}

async fn count_pending_in<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    project: ProjectId,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)
            AND status = 'requested'",
    )
    .bind(project.as_uuid())
    .fetch_one(ex)
    .await?;
    to_u32(n)
}

impl PostgresStore {
    pub(super) async fn wake_settings(
        &self,
        project: ProjectId,
    ) -> StoreResult<ProjectWakeSettings> {
        let row = sqlx::query(
            "SELECT headless_enabled, headless_harness, max_concurrent_runs,
                    daily_run_cap, max_run_minutes, max_budget_usd
               FROM project_wake_settings
              WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)",
        )
        .bind(project.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        let Some(row) = row else {
            return Ok(ProjectWakeSettings::defaults(project));
        };
        Ok(ProjectWakeSettings {
            project_id: project,
            headless_enabled: row.try_get("headless_enabled")?,
            headless_harness: row.try_get("headless_harness")?,
            max_concurrent_runs: to_u32(row.try_get("max_concurrent_runs")?)?,
            daily_run_cap: to_u32(row.try_get("daily_run_cap")?)?,
            max_run_minutes: to_u32(row.try_get("max_run_minutes")?)?,
            max_budget_usd: row.try_get("max_budget_usd")?,
        })
    }

    pub(super) async fn put_wake_settings(
        &self,
        s: &ProjectWakeSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        // The project id resolves through merges in the statement, under `MERGE_LOCK`.
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "INSERT INTO project_wake_settings
                 (project_id, headless_enabled, headless_harness,
                  max_concurrent_runs, daily_run_cap, max_run_minutes, max_budget_usd,
                  updated_at)
             VALUES (COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1),
                     $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (project_id) DO UPDATE SET
                 headless_enabled = excluded.headless_enabled,
                 headless_harness = excluded.headless_harness,
                 max_concurrent_runs = excluded.max_concurrent_runs,
                 daily_run_cap = excluded.daily_run_cap,
                 max_run_minutes = excluded.max_run_minutes,
                 max_budget_usd = excluded.max_budget_usd,
                 updated_at = excluded.updated_at",
        )
        .bind(s.project_id.as_uuid())
        .bind(s.headless_enabled)
        .bind(&s.headless_harness)
        .bind(i64::from(s.max_concurrent_runs))
        .bind(i64::from(s.daily_run_cap))
        .bind(i64::from(s.max_run_minutes))
        .bind(s.max_budget_usd)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn server_settings(&self) -> StoreResult<ServerSettings> {
        let row =
            sqlx::query("SELECT wake_paused, headless_paused FROM server_settings WHERE id = 1")
                .fetch_optional(&mut *self.db.read().await?)
                .await?;
        let Some(row) = row else {
            return Ok(ServerSettings::default());
        };
        Ok(ServerSettings {
            wake_paused: row.try_get("wake_paused")?,
            headless_paused: row.try_get("headless_paused")?,
        })
    }

    pub(super) async fn put_server_settings(
        &self,
        s: &ServerSettings,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO server_settings (id, wake_paused, headless_paused, updated_at)
             VALUES (1, $1, $2, $3)
             ON CONFLICT (scope_id, id) DO UPDATE SET
                 wake_paused = excluded.wake_paused,
                 headless_paused = excluded.headless_paused,
                 updated_at = excluded.updated_at",
        )
        .bind(s.wake_paused)
        .bind(s.headless_paused)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        // The sender resolves through merges in the statement, under `MERGE_LOCK`.
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "INSERT INTO wake_attempts
                 (id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                  outcome, detail, pr_url, created_at)
             VALUES ($1, $2, $3, $4, $5,
                     COALESCE((SELECT merged_into FROM agents WHERE id = $6), $6),
                     $7, $8, $9, $10, $11, $12)",
        )
        .bind(a.id)
        .bind(a.kind.as_str())
        .bind(a.trigger.as_str())
        .bind(a.task_id.map(|t| t.as_uuid()))
        .bind(a.session_id.map(|s| s.as_uuid()))
        .bind(a.from_agent_id.map(|g| g.as_uuid()))
        .bind(a.runner_id)
        .bind(a.run_id)
        .bind(a.outcome.as_str())
        .bind(&a.detail)
        .bind(&a.pr_url)
        .bind(a.at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn insert_wake_attempts(&self, rows: &[WakeAttempt]) -> StoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let col =
            |f: fn(&WakeAttempt) -> Option<uuid::Uuid>| rows.iter().map(f).collect::<Vec<_>>();
        let text = |f: fn(&WakeAttempt) -> Option<String>| rows.iter().map(f).collect::<Vec<_>>();
        let ids: Vec<uuid::Uuid> = rows.iter().map(|a| a.id).collect();
        let at: Vec<OffsetDateTime> = rows.iter().map(|a| a.at).collect();
        let mut tx = begin(&self.db).await?;
        // The senders resolve through merges in the statement, under `MERGE_LOCK`.
        sqlx::query(
            "INSERT INTO wake_attempts
                 (id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                  outcome, detail, pr_url, created_at)
             SELECT r.id, r.kind, r.trigger, r.task_id, r.session_id,
                    COALESCE((SELECT merged_into FROM agents WHERE id = r.from_agent_id),
                             r.from_agent_id),
                    r.runner_id, r.run_id, r.outcome, r.detail, r.pr_url, r.created_at
               FROM UNNEST($1::uuid[], $2::text[], $3::text[], $4::uuid[], $5::uuid[],
                           $6::uuid[], $7::uuid[], $8::uuid[], $9::text[], $10::text[],
                           $11::text[], $12::timestamptz[])
                 AS r(id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                      outcome, detail, pr_url, created_at)",
        )
        .bind(ids)
        .bind(text(|a| Some(a.kind.as_str().to_string())))
        .bind(text(|a| Some(a.trigger.as_str().to_string())))
        .bind(col(|a| a.task_id.map(|t| t.as_uuid())))
        .bind(col(|a| a.session_id.map(|s| s.as_uuid())))
        .bind(col(|a| a.from_agent_id.map(|g| g.as_uuid())))
        .bind(col(|a| a.runner_id))
        .bind(col(|a| a.run_id))
        .bind(text(|a| Some(a.outcome.as_str().to_string())))
        .bind(text(|a| a.detail.clone()))
        .bind(text(|a| a.pr_url.clone()))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn wake_caps(
        &self,
        q: &WakeCapQuery,
    ) -> StoreResult<Vec<(SessionId, WakeCaps)>> {
        if q.sessions.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<uuid::Uuid> = q.sessions.iter().map(|s| s.as_uuid()).collect();
        let rows: Vec<(uuid::Uuid, i64, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT session_id,
                    COUNT(*) FILTER (WHERE outcome = 'sent' AND created_at >= $2
                                       AND (detail IS NULL OR detail <> 'coalesced')),
                    COUNT(*) FILTER (WHERE outcome = 'sent'
                                       AND (detail IS NULL OR detail <> 'coalesced')),
                    COUNT(*) FILTER (WHERE outcome = 'sent' AND task_id = $4
                                       AND created_at >= $5),
                    COUNT(*) FILTER (WHERE task_id = $4
                                       AND (outcome IN ('failed', 'refused')
                                            OR (outcome = 'held' AND created_at >= $5))),
                    COUNT(*) FILTER (WHERE outcome = 'expired' AND task_id IS NOT NULL
                                       AND trigger <> 'force_wake'
                                       AND detail IS NULL AND created_at >= $6
                                       AND (answered IS NULL OR created_at > answered))
               FROM (SELECT session_id, outcome, detail, task_id, trigger, created_at,
                            MAX(CASE WHEN outcome IN ('claimed', 'delivered')
                                     THEN created_at END)
                                OVER (PARTITION BY session_id) AS answered
                       FROM wake_attempts
                      WHERE scope_id = axl_current_scope() AND kind = 'wake'
                        AND session_id = ANY($1)
                        AND created_at >= $3) w
              GROUP BY session_id",
        )
        .bind(ids)
        .bind(q.minute_since)
        .bind(q.hour_since)
        .bind(q.task.map(|t| t.as_uuid()))
        .bind(q.gap_since)
        .bind(q.unanswered_since)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.into_iter()
            .map(|(s, minute, hour, recent, gave_up, unanswered)| {
                Ok((
                    s.into(),
                    WakeCaps {
                        last_minute: to_u32(minute)?,
                        last_hour: to_u32(hour)?,
                        task_recent: to_u32(recent)?,
                        task_gave_up: to_u32(gave_up)?,
                        unanswered: to_u32(unanswered)?,
                    },
                ))
            })
            .collect()
    }

    // Every wake-log read names the scope as well as the row-level security policy: the
    // log's indexes lead with `scope_id`, and a role that bypasses the policy would
    // otherwise leave that column unbound and scan the log.
    pub(super) async fn last_wakes_sent(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<WakeAttempt>> {
        let ids: Vec<uuid::Uuid> = sessions.iter().map(|s| s.as_uuid()).collect();
        sqlx::query(
            "SELECT DISTINCT ON (session_id) id, kind, trigger, task_id, session_id,
                    from_agent_id, runner_id, run_id, outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE scope_id = axl_current_scope() AND session_id = ANY($1) AND kind = 'wake'
                AND outcome = 'sent'
              ORDER BY session_id, created_at DESC, id DESC",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(attempt_from)
        .collect()
    }

    pub(super) async fn last_wake_sent(
        &self,
        session: SessionId,
    ) -> StoreResult<Option<WakeAttempt>> {
        sqlx::query(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE scope_id = axl_current_scope() AND session_id = $1 AND kind = 'wake'
                AND outcome = 'sent'
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(session.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(attempt_from)
        .transpose()
    }

    pub(super) async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        let mut b = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM wake_attempts");
        push_attempt_filter(&mut b, q);
        let n: i64 = b
            .build_query_scalar()
            .fetch_one(&mut *self.db.read().await?)
            .await?;
        to_u32(n)
    }

    pub(super) async fn last_wake_attempts(
        &self,
        q: &AttemptQuery,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<(SessionId, OffsetDateTime)>> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let mut b =
            QueryBuilder::<Postgres>::new("SELECT session_id, MAX(created_at) FROM wake_attempts");
        push_attempt_filter(
            &mut b,
            &AttemptQuery {
                session: None,
                ..q.clone()
            },
        );
        let ids: Vec<uuid::Uuid> = sessions.iter().map(|s| s.as_uuid()).collect();
        b.push(" AND session_id = ANY(")
            .push_bind(ids)
            .push(") GROUP BY session_id");
        let rows: Vec<(uuid::Uuid, OffsetDateTime)> = b
            .build_query_as()
            .fetch_all(&mut *self.db.read().await?)
            .await?;
        Ok(rows.into_iter().map(|(s, at)| (s.into(), at)).collect())
    }

    pub(super) async fn wake_attempts(
        &self,
        q: &AttemptQuery,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        // The same rows `count_wake_attempts` counts, newest first.
        let mut b = QueryBuilder::<Postgres>::new(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts",
        );
        push_attempt_filter(&mut b, q);
        b.push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(i64::from(limit));
        let rows = b.build().fetch_all(&mut *self.db.read().await?).await?;
        rows.iter().map(attempt_from).collect()
    }

    pub(super) async fn retained_wake_attempts(
        &self,
        task: Option<crate::domain::TaskId>,
        session: Option<crate::domain::SessionId>,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        let mut b = QueryBuilder::<Postgres>::new(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts WHERE kind = 'wake'",
        );
        if let Some(task) = task {
            b.push(" AND task_id = ").push_bind(task.as_uuid());
        }
        if let Some(session) = session {
            b.push(" AND session_id = ").push_bind(session.as_uuid());
        }
        b.push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(i64::from(limit));
        let rows = b.build().fetch_all(&mut *self.db.read().await?).await?;
        rows.iter().map(attempt_from).collect()
    }

    pub(super) async fn prune_wake_attempts(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<u64> {
        let batch = i64::from(batch.max(1));
        let mut deleted = 0;
        loop {
            // One short transaction per batch, so the sweep never holds row locks for long.
            let mut tx = begin(&self.db).await?;
            let n = sqlx::query(
                "DELETE FROM wake_attempts WHERE ctid IN (
                     SELECT ctid FROM wake_attempts
                      WHERE scope_id = axl_current_scope() AND created_at < $1 LIMIT $2)",
            )
            .bind(before)
            .bind(batch)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            tx.commit().await?;
            deleted += n;
            if n < batch as u64 {
                return Ok(deleted);
            }
        }
    }

    pub(super) async fn project_wake_attempts(
        &self,
        project: ProjectId,
        triggers: &[crate::domain::WakeTrigger],
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        let list: Vec<&str> = triggers.iter().map(|t| t.as_str()).collect();
        let rows = sqlx::query(
            "SELECT w.id, w.kind, w.trigger, w.task_id, w.session_id, w.from_agent_id,
                    w.runner_id, w.run_id, w.outcome, w.detail, w.pr_url, w.created_at
               FROM wake_attempts w
               JOIN tasks t ON t.scope_id = w.scope_id AND t.id = w.task_id
              WHERE w.scope_id = axl_current_scope() AND w.kind = $1 AND w.outcome = $2
                AND t.project_id = $3
                AND w.trigger = ANY($4::text[])
              ORDER BY w.created_at DESC, w.id DESC
              LIMIT $5",
        )
        .bind(crate::domain::WakeKind::Wake.as_str())
        .bind(crate::domain::WakeOutcome::Sent.as_str())
        .bind(project.as_uuid())
        .bind(&list)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(attempt_from).collect()
    }

    pub(super) async fn find_request(
        &self,
        from: AgentId,
        project: ProjectId,
        dedupe_key: &str,
        since: OffsetDateTime,
    ) -> StoreResult<Option<Task>> {
        find_request_in(
            &mut *self.db.read().await?,
            from,
            project,
            dedupe_key,
            since,
        )
        .await
    }

    pub(super) async fn count_requests_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<u32> {
        count_requests_in(&mut *self.db.read().await?, from, since).await
    }

    pub(super) async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        oldest_request_in(&mut *self.db.read().await?, from, since).await
    }

    pub(super) async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32> {
        count_pending_in(&mut *self.db.read().await?, project).await
    }

    pub(super) async fn insert_request(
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
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): it also serialises concurrent requests, so
        // the dedupe lookup, the caps and the insert see one another.
        task_lock(&mut tx).await?;
        // Project, sender and chain ids resolve through merges here, under `MERGE_LOCK`, so
        // the caps count the surviving agent's and project's requests.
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
            let status: Option<String> = sqlx::query_scalar(
                "SELECT CASE WHEN plan_only AND status = 'open' THEN 'backlog'
                                 ELSE status END
                       FROM tasks WHERE id = $1 FOR SHARE",
            )
            .bind(parent.as_uuid())
            .fetch_optional(&mut *tx)
            .await?;
            if status.as_deref() == Some("planning") {
                tx.commit().await?;
                return Ok(RequestInsert::ParentPlanning);
            }
            if status.as_deref() == Some("backlog") {
                tx.commit().await?;
                return Ok(RequestInsert::ParentBacklog);
            }
        }
        write_task_rows(&mut tx, task, &[], token, event, first_message).await?;
        tx.commit().await?;
        Ok(RequestInsert::Inserted)
    }

    // ---- receiver leases (harness adapters, step 1b) ----

    pub(super) async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        let mut tx = begin(&self.db).await?;
        // The WHERE clause is the rule: no lease, an expired one, our own, or a takeover.
        // Postgres re-checks it on the locked row, so of two racing claims one wins.
        let won = sqlx::query_scalar::<_, OffsetDateTime>(
            "UPDATE sessions SET receiver_id = $1, receiver_until = $2
              WHERE id = $3
                AND (receiver_id IS NULL OR receiver_until IS NULL OR receiver_until <= $4
                     OR receiver_id = $1 OR $5)
             RETURNING receiver_until",
        )
        .bind(&c.receiver)
        .bind(c.until)
        .bind(c.session.as_uuid())
        .bind(c.now)
        .bind(c.replace)
        .fetch_optional(&mut *tx)
        .await?;
        let claim = match won {
            Some(until) => ReceiverClaim::Held { until },
            None => {
                let row =
                    sqlx::query("SELECT receiver_id, receiver_until FROM sessions WHERE id = $1")
                        .bind(c.session.as_uuid())
                        .fetch_optional(&mut *tx)
                        .await?
                        .ok_or(StoreError::NotFound("session"))?;
                let holder: Option<String> = row.try_get("receiver_id")?;
                let until: Option<OffsetDateTime> = row.try_get("receiver_until")?;
                match (holder, until) {
                    (Some(holder), Some(until)) => ReceiverClaim::Taken { holder, until },
                    _ => return Err(StoreError::Corrupt("receiver lease without holder".into())),
                }
            }
        };
        tx.commit().await?;
        Ok(claim)
    }

    pub(super) async fn renew_receiver(
        &self,
        session: SessionId,
        receiver: &str,
        until: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE sessions SET receiver_until = $1 WHERE id = $2 AND receiver_id = $3",
        )
        .bind(until)
        .bind(session.as_uuid())
        .bind(receiver)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn release_receiver(
        &self,
        session: SessionId,
        receiver: &str,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE sessions SET receiver_id = NULL, receiver_until = NULL,
                    wake_channel = CASE WHEN wake_channel = 'monitor' THEN 'none'
                                        ELSE wake_channel END
              WHERE id = $1 AND receiver_id = $2",
        )
        .bind(session.as_uuid())
        .bind(receiver)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn receiver_lease(
        &self,
        session: SessionId,
    ) -> StoreResult<Option<ReceiverLease>> {
        let row = sqlx::query(
            "SELECT receiver_id, receiver_until FROM sessions
              WHERE id = $1 AND receiver_id IS NOT NULL AND receiver_until IS NOT NULL",
        )
        .bind(session.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|row| {
            Ok(ReceiverLease {
                receiver: row.try_get("receiver_id")?,
                until: row.try_get("receiver_until")?,
            })
        })
        .transpose()
    }

    pub(super) async fn expire_receivers(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<SessionId>> {
        let mut tx = begin(&self.db).await?;
        let mut ids: Vec<SessionId> = sqlx::query_scalar::<_, uuid::Uuid>(
            "UPDATE sessions SET receiver_id = NULL, receiver_until = NULL,
                    wake_channel = CASE WHEN wake_channel = 'monitor' THEN 'none'
                                        ELSE wake_channel END
              WHERE receiver_id IS NOT NULL
                AND (receiver_until IS NULL OR receiver_until <= $1)
              RETURNING id",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(Into::into)
        .collect();
        tx.commit().await?;
        ids.sort_by_key(|s| s.as_uuid());
        Ok(ids)
    }
}

/// Appends the `WHERE` clause of an [`AttemptQuery`]: only the predicates of the filters
/// that are set, so each read is a range of the `(scope_id, session_id, created_at)` or
/// `(scope_id, task_id, created_at)` index rather than a scan of the whole log. The scope is
/// named explicitly as well as by the row-level security policy, so the index's leading
/// column is bound even for a role that bypasses the policy.
fn push_attempt_filter(b: &mut QueryBuilder<Postgres>, q: &AttemptQuery) {
    b.push(" WHERE scope_id = axl_current_scope() AND kind = ")
        .push_bind(q.kind.as_str())
        .push(" AND outcome = ")
        .push_bind(q.outcome.as_str())
        .push(" AND created_at >= ")
        .push_bind(q.since);
    if let Some(session) = q.session {
        b.push(" AND session_id = ").push_bind(session.as_uuid());
    }
    if let Some(task) = q.task {
        b.push(" AND task_id = ").push_bind(task.as_uuid());
    }
    if let Some(agent) = q.from_agent {
        // A row matches when its sender, resolved through a merge, is the filter agent
        // resolved the same way: `COALESCE(merged_into, id)` of both sides is equal. The
        // senders that resolve to canonical `c` are `c` itself while it is not merged away,
        // every agent merged into `c`, and `c` when it has no agent row at all (a row with no
        // agent resolves to itself). The list is computed once, not per row.
        b.push(
            " AND from_agent_id IN (
                WITH c(id) AS (SELECT COALESCE(
                    (SELECT merged_into FROM agents WHERE id = ",
        )
        .push_bind(agent.as_uuid())
        .push("), ")
        .push_bind(agent.as_uuid())
        .push(
            "::uuid))
                SELECT a.id FROM agents a, c
                 WHERE a.merged_into = c.id OR (a.merged_into IS NULL AND a.id = c.id)
                UNION ALL
                SELECT c.id FROM c WHERE NOT EXISTS (SELECT 1 FROM agents WHERE id = c.id))",
        );
    }
    if let Some(triggers) = &q.triggers {
        let list: Vec<&str> = triggers.iter().map(|t| t.as_str()).collect();
        b.push(" AND trigger = ANY(")
            .push_bind(list)
            .push("::text[])");
    }
    if q.per_prompt {
        b.push(" AND detail IS DISTINCT FROM 'coalesced'");
    }
}
