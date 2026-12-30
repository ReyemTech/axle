//! Wake-up: requests, per-project and server settings, and the wake log.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;

use crate::domain::{
    AgentId, Message, ProjectId, ProjectWakeSettings, ServerSettings, SessionId, Task, TaskEvent,
    TokenId, WakeAttempt,
};
use crate::store::{
    AttemptQuery, ClaimReceiver, ReceiverClaim, ReceiverLease, RequestAdmission, RequestInsert,
    StoreError, StoreResult, WakeCapQuery, WakeCaps, to_u32,
};

use super::SqliteStore;
use super::common::{live_task, opt_uuid, parse_text, task_from, ts, uuid_of, write_task_rows};
use sqlx::AssertSqlSafe;

fn attempt_from(row: &SqliteRow) -> StoreResult<WakeAttempt> {
    Ok(WakeAttempt {
        id: uuid_of(row.try_get("id")?)?,
        kind: parse_text(row.try_get("kind")?)?,
        trigger: parse_text(row.try_get("trigger")?)?,
        task_id: opt_uuid(row, "task_id")?,
        session_id: opt_uuid(row, "session_id")?,
        from_agent_id: opt_uuid(row, "from_agent_id")?,
        runner_id: opt_uuid(row, "runner_id")?,
        run_id: opt_uuid(row, "run_id")?,
        outcome: parse_text(row.try_get("outcome")?)?,
        detail: row.try_get("detail")?,
        pr_url: row.try_get("pr_url")?,
        at: ts::dec(row.try_get("created_at")?)?,
    })
}

async fn find_request_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    in_scope: &str,
    from: AgentId,
    project: ProjectId,
    dedupe_key: &str,
    since: OffsetDateTime,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
           WHERE scope_id = ?1 AND created_by_agent_id = COALESCE((SELECT merged_into FROM agents
             WHERE scope_id = ?1 AND id = ?2), ?2)
             AND project_id = COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1
               AND id = ?3), ?3)
             AND request_dedupe_key = ?4
             AND created_at >= ?5
           ORDER BY created_at DESC, id DESC LIMIT 1"
    ))
    .bind(in_scope)
    .bind(from.to_string())
    .bind(project.to_string())
    .bind(dedupe_key)
    .bind(ts::enc(since))
    .fetch_optional(ex)
    .await?
    .as_ref()
    .map(task_from)
    .transpose()
}

async fn count_requests_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    in_scope: &str,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE scope_id = ?1 AND created_by_agent_id = COALESCE((SELECT merged_into FROM agents
            WHERE scope_id = ?1 AND id = ?2), ?2)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= ?3",
    )
    .bind(in_scope)
    .bind(from.to_string())
    .bind(ts::enc(since))
    .fetch_one(ex)
    .await?;
    to_u32(n)
}

async fn oldest_request_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    in_scope: &str,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<Option<OffsetDateTime>> {
    let oldest: Option<String> = sqlx::query_scalar(
        "SELECT MIN(created_at) FROM tasks
          WHERE scope_id = ?1 AND created_by_agent_id = COALESCE((SELECT merged_into FROM agents
            WHERE scope_id = ?1 AND id = ?2), ?2)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= ?3",
    )
    .bind(in_scope)
    .bind(from.to_string())
    .bind(ts::enc(since))
    .fetch_one(ex)
    .await?;
    oldest.as_deref().map(ts::dec).transpose()
}

async fn count_pending_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    in_scope: &str,
    project: ProjectId,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE scope_id = ?1 AND project_id = COALESCE((SELECT merged_into FROM projects
            WHERE scope_id = ?1 AND id = ?2), ?2)
            AND status = 'requested'",
    )
    .bind(in_scope)
    .bind(project.to_string())
    .fetch_one(ex)
    .await?;
    to_u32(n)
}

impl SqliteStore {
    pub(super) async fn wake_settings(
        &self,
        project: ProjectId,
    ) -> StoreResult<ProjectWakeSettings> {
        let in_scope = self.db.scope();
        let row = sqlx::query(
            "SELECT headless_enabled, headless_harness, max_concurrent_runs,
                    daily_run_cap, max_run_minutes, max_budget_usd
               FROM project_wake_settings
              WHERE scope_id = ?1 AND project_id = COALESCE((SELECT merged_into FROM projects
                WHERE scope_id = ?1 AND id = ?2), ?2)",
        )
        .bind(in_scope)
        .bind(project.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO project_wake_settings
                 (scope_id, project_id, headless_enabled, headless_harness,
                  max_concurrent_runs, daily_run_cap, max_run_minutes, max_budget_usd,
                  updated_at)
             VALUES (?2, COALESCE((SELECT merged_into FROM projects WHERE scope_id = ?1
               AND id = ?3), ?3),
                     ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (project_id) DO UPDATE SET
                 headless_enabled = excluded.headless_enabled,
                 headless_harness = excluded.headless_harness,
                 max_concurrent_runs = excluded.max_concurrent_runs,
                 daily_run_cap = excluded.daily_run_cap,
                 max_run_minutes = excluded.max_run_minutes,
                 max_budget_usd = excluded.max_budget_usd,
                 updated_at = excluded.updated_at",
        )
        .bind(in_scope)
        .bind(in_scope)
        .bind(s.project_id.to_string())
        .bind(s.headless_enabled)
        .bind(&s.headless_harness)
        .bind(i64::from(s.max_concurrent_runs))
        .bind(i64::from(s.daily_run_cap))
        .bind(i64::from(s.max_run_minutes))
        .bind(s.max_budget_usd)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn server_settings(&self) -> StoreResult<ServerSettings> {
        let in_scope = self.db.scope();
        let row = sqlx::query(
            "SELECT wake_paused, headless_paused FROM server_settings
                         WHERE scope_id = ?1 AND id = 1",
        )
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO server_settings (scope_id, id, wake_paused, headless_paused, updated_at)
             VALUES (?1, 1, ?2, ?3, ?4)
             ON CONFLICT (scope_id, id) DO UPDATE SET
                 wake_paused = excluded.wake_paused,
                 headless_paused = excluded.headless_paused,
                 updated_at = excluded.updated_at",
        )
        .bind(in_scope)
        .bind(s.wake_paused)
        .bind(s.headless_paused)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn insert_wake_attempt(&self, a: &WakeAttempt) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO wake_attempts
                 (scope_id, id, kind, trigger, task_id, session_id, from_agent_id, runner_id,
                  run_id,
                  outcome, detail, pr_url, created_at)
             VALUES (?2, ?3, ?4, ?5, ?6, ?7,
                     COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1 AND id = ?8), ?8),
                     ?9, ?10, ?11, ?12, ?13, ?14)",
        )
        .bind(in_scope)
        .bind(in_scope)
        .bind(a.id.to_string())
        .bind(a.kind.as_str())
        .bind(a.trigger.as_str())
        .bind(a.task_id.map(|t| t.to_string()))
        .bind(a.session_id.map(|s| s.to_string()))
        .bind(a.from_agent_id.map(|g| g.to_string()))
        .bind(a.runner_id.map(|r| r.to_string()))
        .bind(a.run_id.map(|r| r.to_string()))
        .bind(a.outcome.as_str())
        .bind(&a.detail)
        .bind(&a.pr_url)
        .bind(ts::enc(a.at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn insert_wake_attempts(&self, rows: &[WakeAttempt]) -> StoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let listed: Vec<serde_json::Value> = rows
            .iter()
            .map(|a| {
                serde_json::json!({
                    "id": a.id.to_string(),
                    "kind": a.kind.as_str(),
                    "trigger": a.trigger.as_str(),
                    "task": a.task_id.map(|t| t.to_string()),
                    "session": a.session_id.map(|s| s.to_string()),
                    "from": a.from_agent_id.map(|g| g.to_string()),
                    "runner": a.runner_id.map(|r| r.to_string()),
                    "run": a.run_id.map(|r| r.to_string()),
                    "outcome": a.outcome.as_str(),
                    "detail": a.detail,
                    "pr_url": a.pr_url,
                    "at": ts::enc(a.at),
                })
            })
            .collect();
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO wake_attempts
                 (scope_id, id, kind, trigger, task_id, session_id, from_agent_id, runner_id,
                  run_id, outcome, detail, pr_url, created_at)
             SELECT ?1, json_extract(value, '$.id'), json_extract(value, '$.kind'),
                    json_extract(value, '$.trigger'), json_extract(value, '$.task'),
                    json_extract(value, '$.session'),
                    COALESCE((SELECT merged_into FROM agents
                               WHERE scope_id = ?1 AND id = json_extract(value, '$.from')),
                             json_extract(value, '$.from')),
                    json_extract(value, '$.runner'), json_extract(value, '$.run'),
                    json_extract(value, '$.outcome'), json_extract(value, '$.detail'),
                    json_extract(value, '$.pr_url'), json_extract(value, '$.at')
               FROM json_each(?2)",
        )
        .bind(in_scope)
        .bind(serde_json::Value::Array(listed).to_string())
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
        let listed =
            serde_json::to_string(&q.sessions.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        let rows: Vec<(String, i64, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT session_id,
                    SUM(CASE WHEN outcome = 'sent' AND created_at >= ?3
                              AND (detail IS NULL OR detail <> 'coalesced') THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'sent'
                              AND (detail IS NULL OR detail <> 'coalesced') THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'sent' AND task_id = ?5 AND created_at >= ?6
                             THEN 1 ELSE 0 END),
                    SUM(CASE WHEN task_id = ?5
                              AND (outcome IN ('failed', 'refused')
                                   OR (outcome = 'held' AND created_at >= ?6))
                             THEN 1 ELSE 0 END),
                    SUM(CASE WHEN outcome = 'expired' AND task_id IS NOT NULL
                              AND trigger <> 'force_wake'
                              AND detail IS NULL AND created_at >= ?7
                              AND (answered IS NULL OR created_at > answered)
                             THEN 1 ELSE 0 END)
               FROM (SELECT session_id, outcome, detail, task_id, trigger, created_at,
                            MAX(CASE WHEN outcome IN ('claimed', 'delivered')
                                     THEN created_at END)
                                OVER (PARTITION BY session_id) AS answered
                       FROM wake_attempts
                      WHERE scope_id = ?1 AND kind = 'wake'
                        AND session_id IN (SELECT value FROM json_each(?2))
                        AND created_at >= ?4) w
              GROUP BY session_id",
        )
        .bind(self.db.scope())
        .bind(listed)
        .bind(ts::enc(q.minute_since))
        .bind(ts::enc(q.hour_since))
        .bind(q.task.map(|t| t.to_string()))
        .bind(ts::enc(q.gap_since))
        .bind(ts::enc(q.unanswered_since))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.into_iter()
            .map(|(s, minute, hour, recent, gave_up, unanswered)| {
                Ok((
                    uuid_of(&s)?,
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

    pub(super) async fn last_wakes_sent(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<WakeAttempt>> {
        let listed =
            serde_json::to_string(&sessions.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .expect("strings serialize");
        sqlx::query(
            "SELECT w.id, w.kind, w.trigger, w.task_id, w.session_id, w.from_agent_id,
                    w.runner_id, w.run_id, w.outcome, w.detail, w.pr_url, w.created_at
               FROM (SELECT DISTINCT value AS listed_id FROM json_each(?2)) j
               CROSS JOIN wake_attempts w
              WHERE w.scope_id = ?1 AND w.session_id = j.listed_id
                AND w.id = (SELECT b.id FROM wake_attempts b
                             WHERE b.scope_id = ?1 AND b.session_id = j.listed_id
                               AND b.kind = 'wake' AND b.outcome = 'sent'
                             ORDER BY b.created_at DESC, b.id DESC LIMIT 1)",
        )
        .bind(self.db.scope())
        .bind(listed)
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
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE scope_id = ?1 AND session_id = ?2 AND kind = 'wake' AND outcome = 'sent'
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(attempt_from)
        .transpose()
    }

    pub(super) async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        let in_scope = self.db.scope();
        let f = AttemptFilter::new(q);
        let sql = format!(
            "{}{}",
            "SELECT COUNT(*) FROM wake_attempts WHERE scope_id = ?1", f.sql
        );
        let mut query = sqlx::query_scalar(AssertSqlSafe(sql)).bind(in_scope);
        for arg in f.args {
            query = query.bind(arg);
        }
        let n: i64 = query.fetch_one(&mut *self.db.read().await?).await?;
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
        let in_scope = self.db.scope();
        let mut f = AttemptFilter::new(&AttemptQuery {
            session: None,
            ..q.clone()
        });
        let ids: Vec<String> = sessions.iter().map(|s| s.to_string()).collect();
        let list = f.param(serde_json::to_string(&ids).expect("strings serialize"));
        let sql = format!(
            "SELECT session_id, MAX(created_at) FROM wake_attempts WHERE scope_id = ?1{} \
             AND session_id IN (SELECT value FROM json_each({list})) GROUP BY session_id",
            f.sql
        );
        let mut query = sqlx::query_as::<_, (String, String)>(AssertSqlSafe(sql)).bind(in_scope);
        for arg in f.args {
            query = query.bind(arg);
        }
        query
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|(s, at)| Ok((uuid_of(s)?, ts::dec(at)?)))
            .collect()
    }

    pub(super) async fn wake_attempts(
        &self,
        q: &AttemptQuery,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        let in_scope = self.db.scope();
        // The same rows `count_wake_attempts` counts, newest first.
        let f = AttemptFilter::new(q);
        // `limit` is a number, written into the statement as one.
        let sql = format!(
            "{}{} ORDER BY created_at DESC, id DESC LIMIT {limit}",
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts WHERE scope_id = ?1",
            f.sql
        );
        let mut query = sqlx::query(AssertSqlSafe(sql)).bind(in_scope);
        for arg in f.args {
            query = query.bind(arg);
        }
        let rows = query.fetch_all(&mut *self.db.read().await?).await?;
        rows.iter().map(attempt_from).collect()
    }

    pub(super) async fn retained_wake_attempts(
        &self,
        task: Option<crate::domain::TaskId>,
        session: Option<crate::domain::SessionId>,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        let rows = sqlx::query(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE scope_id = ?1 AND kind = 'wake'
                AND (?2 IS NULL OR task_id = ?2)
                AND (?3 IS NULL OR session_id = ?3)
              ORDER BY created_at DESC, id DESC LIMIT ?4",
        )
        .bind(self.db.scope())
        .bind(task.map(|id| id.to_string()))
        .bind(session.map(|id| id.to_string()))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(attempt_from).collect()
    }

    pub(super) async fn prune_wake_attempts(
        &self,
        before: OffsetDateTime,
        batch: u32,
    ) -> StoreResult<u64> {
        let in_scope = self.db.scope();
        let batch = i64::from(batch.max(1));
        let mut deleted = 0;
        loop {
            // One short write per batch, so routing (which writes the log) waits for at most
            // one batch, never the whole sweep.
            let mut tx = self.db.write().await?;
            let n = sqlx::query(
                "DELETE FROM wake_attempts WHERE scope_id = ?1 AND rowid IN (
                     SELECT rowid FROM wake_attempts
                      WHERE scope_id = ?1 AND created_at < ?2 LIMIT ?3)",
            )
            .bind(in_scope)
            .bind(ts::enc(before))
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
        let in_scope = self.db.scope();
        let list = format!(
            ",{},",
            triggers
                .iter()
                .map(|t| t.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        let rows = sqlx::query(
            "SELECT w.id, w.kind, w.trigger, w.task_id, w.session_id, w.from_agent_id,
                    w.runner_id, w.run_id, w.outcome, w.detail, w.pr_url, w.created_at
               FROM wake_attempts w
               JOIN tasks t ON t.scope_id = ?1 AND t.id = w.task_id
              WHERE w.scope_id = ?1 AND w.kind = ?2 AND w.outcome = ?3 AND t.project_id = ?4
                AND instr(?5, ',' || w.trigger || ',') > 0
              ORDER BY w.created_at DESC, w.id DESC
              LIMIT ?6",
        )
        .bind(in_scope)
        .bind(crate::domain::WakeKind::Wake.as_str())
        .bind(crate::domain::WakeOutcome::Sent.as_str())
        .bind(project.to_string())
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
            self.db.scope(),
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
        count_requests_in(&mut *self.db.read().await?, self.db.scope(), from, since).await
    }

    pub(super) async fn oldest_request_by(
        &self,
        from: AgentId,
        since: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        oldest_request_in(&mut *self.db.read().await?, self.db.scope(), from, since).await
    }

    pub(super) async fn count_pending_requests(&self, project: ProjectId) -> StoreResult<u32> {
        count_pending_in(&mut *self.db.read().await?, self.db.scope(), project).await
    }

    pub(super) async fn insert_request(
        &self,
        task: &Task,
        token: Option<TokenId>,
        event: &TaskEvent,
        first_message: &Message,
        admit: &RequestAdmission,
    ) -> StoreResult<RequestInsert> {
        let in_scope = self.db.scope();
        let key = task
            .request_dedupe_key
            .as_deref()
            .ok_or_else(|| StoreError::Corrupt(format!("request {} has no dedupe key", task.id)))?;
        let mut tx = self.db.write().await?;
        // BEGIN IMMEDIATE takes the write lock first, so concurrent requests see one another.
        // Project, sender and chain ids resolve through merges under it, so the caps count
        // the surviving agent's and project's requests.
        let live = live_task(&mut tx, in_scope, task).await?;
        let task = &live;
        let from = task.created_by.ids().0.ok_or_else(|| {
            StoreError::Corrupt(format!("request {} has no creating agent", task.id))
        })?;
        if let Some(existing) = find_request_in(
            &mut *tx,
            in_scope,
            from,
            task.project_id,
            key,
            admit.dedupe_since,
        )
        .await?
        {
            tx.commit().await?;
            return Ok(RequestInsert::Existing(Box::new(existing)));
        }
        if count_requests_in(&mut *tx, in_scope, from, admit.rate_since).await? >= admit.per_hour {
            let oldest = oldest_request_in(&mut *tx, in_scope, from, admit.rate_since)
                .await?
                .unwrap_or(task.created_at);
            tx.commit().await?;
            return Ok(RequestInsert::TooMany { oldest });
        }
        if count_pending_in(&mut *tx, in_scope, task.project_id).await? >= admit.pending_cap {
            tx.commit().await?;
            return Ok(RequestInsert::ProjectFull);
        }
        if let Some(parent) = task.parent_id {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT CASE WHEN plan_only = 1 AND status = 'open' THEN 'backlog'
                                 ELSE status END
                       FROM tasks WHERE scope_id = ?1 AND id = ?2",
            )
            .bind(in_scope)
            .bind(parent.to_string())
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
        write_task_rows(&mut tx, in_scope, task, &[], token, event, first_message).await?;
        tx.commit().await?;
        Ok(RequestInsert::Inserted)
    }

    // ---- receiver leases (harness adapters, step 1b) ----

    pub(super) async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        // The WHERE clause is the rule: no lease, an expired one, our own, or a takeover.
        let won = sqlx::query_scalar::<_, String>(
            "UPDATE sessions SET receiver_id = ?2, receiver_until = ?3
              WHERE scope_id = ?1 AND id = ?4
                AND (receiver_id IS NULL OR receiver_until IS NULL OR receiver_until <= ?5
                     OR receiver_id = ?2 OR ?6)
             RETURNING receiver_until",
        )
        .bind(in_scope)
        .bind(&c.receiver)
        .bind(ts::enc(c.until))
        .bind(c.session.to_string())
        .bind(ts::enc(c.now))
        .bind(c.replace)
        .fetch_optional(&mut *tx)
        .await?;
        let claim = match won {
            Some(until) => ReceiverClaim::Held {
                until: ts::dec(&until)?,
            },
            None => {
                let row = sqlx::query(
                    "SELECT receiver_id, receiver_until FROM sessions
                                 WHERE scope_id = ?1 AND id = ?2",
                )
                .bind(in_scope)
                .bind(c.session.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(StoreError::NotFound("session"))?;
                let holder: Option<String> = row.try_get("receiver_id")?;
                let until: Option<String> = row.try_get("receiver_until")?;
                match (holder, until) {
                    (Some(holder), Some(until)) => ReceiverClaim::Taken {
                        holder,
                        until: ts::dec(&until)?,
                    },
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET receiver_until = ?2 WHERE scope_id = ?1 AND id = ?3
                         AND receiver_id = ?4",
        )
        .bind(in_scope)
        .bind(ts::enc(until))
        .bind(session.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET receiver_id = NULL, receiver_until = NULL,
                    wake_channel = CASE WHEN wake_channel = 'monitor' THEN 'none'
                                        ELSE wake_channel END
              WHERE scope_id = ?1 AND id = ?2 AND receiver_id = ?3",
        )
        .bind(in_scope)
        .bind(session.to_string())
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
        let in_scope = self.db.scope();
        let row = sqlx::query(
            "SELECT receiver_id, receiver_until FROM sessions
              WHERE scope_id = ?1 AND id = ?2 AND receiver_id IS NOT NULL
                AND receiver_until IS NOT NULL",
        )
        .bind(in_scope)
        .bind(session.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        row.map(|row| {
            Ok(ReceiverLease {
                receiver: row.try_get("receiver_id")?,
                until: ts::dec(row.try_get("receiver_until")?)?,
            })
        })
        .transpose()
    }

    pub(super) async fn expire_receivers(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<SessionId>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let mut ids = sqlx::query_scalar::<_, String>(
            "UPDATE sessions SET receiver_id = NULL, receiver_until = NULL,
                    wake_channel = CASE WHEN wake_channel = 'monitor' THEN 'none'
                                        ELSE wake_channel END
              WHERE scope_id = ?1 AND receiver_id IS NOT NULL
                AND (receiver_until IS NULL OR receiver_until <= ?2)
              RETURNING id",
        )
        .bind(in_scope)
        .bind(ts::enc(now))
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|s| uuid_of(s))
        .collect::<StoreResult<Vec<SessionId>>>()?;
        tx.commit().await?;
        ids.sort_by_key(|s| s.as_uuid());
        Ok(ids)
    }
}

/// The predicates of an [`AttemptQuery`] after `scope_id = ?1`: only those of the filters
/// that are set, so each read is a range of the `(scope_id, session_id, created_at)` or
/// `(scope_id, task_id, created_at)` index rather than a scan of the whole log. Every bind is
/// numbered (`?2` on, text), so the scope keeps `?1`.
struct AttemptFilter {
    sql: String,
    args: Vec<String>,
}

impl AttemptFilter {
    fn new(q: &AttemptQuery) -> Self {
        let mut f = Self {
            sql: String::new(),
            args: Vec::new(),
        };
        let kind = f.param(q.kind.as_str().to_string());
        let outcome = f.param(q.outcome.as_str().to_string());
        let since = f.param(ts::enc(q.since));
        f.sql = format!(" AND kind = {kind} AND outcome = {outcome} AND created_at >= {since}");
        if let Some(session) = q.session {
            let p = f.param(session.to_string());
            f.sql.push_str(&format!(" AND session_id = {p}"));
        }
        if let Some(task) = q.task {
            let p = f.param(task.to_string());
            f.sql.push_str(&format!(" AND task_id = {p}"));
        }
        if let Some(agent) = q.from_agent {
            // A row matches when its sender, resolved through a merge, is the filter agent
            // resolved the same way: `COALESCE(merged_into, id)` of both sides is equal. The
            // senders that resolve to canonical `c` are `c` itself while it is not merged
            // away, every agent merged into `c`, and `c` when it has no agent row at all (a
            // row with no agent resolves to itself). The list is computed once, not per row.
            let p = f.param(agent.to_string());
            f.sql.push_str(concat!(
                " AND from_agent_id IN (WITH c(id) AS (SELECT COALESCE(",
                "(SELECT merged_into FROM agents WHERE scope_id = ?1 AND id = "
            ));
            f.sql.push_str(&format!("{p}), {p}))"));
            f.sql.push_str(concat!(
                " SELECT a.id FROM agents a, c WHERE a.scope_id = ?1",
                " AND (a.merged_into = c.id OR (a.merged_into IS NULL AND a.id = c.id))",
                " UNION ALL SELECT c.id FROM c WHERE NOT EXISTS",
                " (SELECT 1 FROM agents WHERE scope_id = ?1 AND id = c.id))"
            ));
        }
        if let Some(triggers) = &q.triggers {
            if triggers.is_empty() {
                f.sql.push_str(" AND 0");
            } else {
                let list: Vec<String> = triggers
                    .iter()
                    .map(|t| f.param(t.as_str().to_string()))
                    .collect();
                f.sql
                    .push_str(&format!(" AND trigger IN ({})", list.join(", ")));
            }
        }
        if q.per_prompt {
            f.sql
                .push_str(" AND (detail IS NULL OR detail <> 'coalesced')");
        }
        f
    }

    /// Adds a bind and returns its placeholder (`?2` for the first: `?1` is the scope).
    fn param(&mut self, value: String) -> String {
        self.args.push(value);
        format!("?{}", self.args.len() + 1)
    }
}
