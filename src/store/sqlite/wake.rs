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
    StoreError, StoreResult, to_u32,
};

use super::SqliteStore;
use super::common::{live_task, opt_uuid, parse_text, task_from, ts, uuid_of, write_task_rows};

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
    from: AgentId,
    project: ProjectId,
    dedupe_key: &str,
    since: OffsetDateTime,
) -> StoreResult<Option<Task>> {
    sqlx::query(concat!(
        "SELECT ",
        task_cols!(),
        " FROM tasks
           WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)
             AND project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?2), ?2)
             AND request_dedupe_key = ?3
             AND created_at >= ?4
           ORDER BY created_at DESC, id DESC LIMIT 1"
    ))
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
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= ?2",
    )
    .bind(from.to_string())
    .bind(ts::enc(since))
    .fetch_one(ex)
    .await?;
    to_u32(n)
}

async fn oldest_request_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    from: AgentId,
    since: OffsetDateTime,
) -> StoreResult<Option<OffsetDateTime>> {
    let oldest: Option<String> = sqlx::query_scalar(
        "SELECT MIN(created_at) FROM tasks
          WHERE created_by_agent_id = COALESCE((SELECT merged_into FROM agents WHERE id = ?1), ?1)
            AND request_dedupe_key IS NOT NULL
            AND created_at >= ?2",
    )
    .bind(from.to_string())
    .bind(ts::enc(since))
    .fetch_one(ex)
    .await?;
    oldest.as_deref().map(ts::dec).transpose()
}

async fn count_pending_in<'e>(
    ex: impl sqlx::SqliteExecutor<'e>,
    project: ProjectId,
) -> StoreResult<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks
          WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)
            AND status = 'requested'",
    )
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
        let row = sqlx::query(
            "SELECT headless_enabled, headless_harness, max_concurrent_runs,
                    daily_run_cap, max_run_minutes, max_budget_usd
               FROM project_wake_settings
              WHERE project_id = COALESCE((SELECT merged_into FROM projects WHERE id = ?1), ?1)",
        )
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
             VALUES (?1, COALESCE((SELECT merged_into FROM projects WHERE id = ?2), ?2),
                     ?3, ?4, ?5, ?6, ?7, ?8, ?9)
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
             VALUES (?1, ?2, ?3, ?4, ?5, ?6,
                     COALESCE((SELECT merged_into FROM agents WHERE id = ?7), ?7),
                     ?8, ?9, ?10, ?11, ?12, ?13)",
        )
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

    pub(super) async fn last_wake_sent(
        &self,
        session: SessionId,
    ) -> StoreResult<Option<WakeAttempt>> {
        sqlx::query(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE session_id = ? AND kind = 'wake' AND outcome = 'sent'
              ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(session.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(attempt_from)
        .transpose()
    }

    pub(super) async fn count_wake_attempts(&self, q: &AttemptQuery) -> StoreResult<u32> {
        let triggers = q.triggers.as_ref().map(|list| {
            format!(
                ",{},",
                list.iter()
                    .map(|t| t.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        });
        let session = q.session.map(|s| s.to_string());
        let task = q.task.map(|t| t.to_string());
        let from_agent = q.from_agent.map(|a| a.to_string());
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wake_attempts
              WHERE kind = ? AND outcome = ? AND created_at >= ?
                AND (? IS NULL OR session_id = ?)
                AND (? IS NULL OR task_id = ?)
                AND (? IS NULL
                     OR COALESCE((SELECT merged_into FROM agents WHERE id = from_agent_id),
                                 from_agent_id)
                        = COALESCE((SELECT merged_into FROM agents WHERE id = ?), ?))
                AND (? IS NULL OR instr(?, ',' || trigger || ',') > 0)
                AND (NOT ? OR detail IS NULL OR detail <> 'coalesced')",
        )
        .bind(q.kind.as_str())
        .bind(q.outcome.as_str())
        .bind(ts::enc(q.since))
        .bind(&session)
        .bind(&session)
        .bind(&task)
        .bind(&task)
        .bind(&from_agent)
        .bind(&from_agent)
        .bind(&from_agent)
        .bind(&triggers)
        .bind(&triggers)
        .bind(q.per_prompt)
        .fetch_one(&mut *self.db.read().await?)
        .await?;
        to_u32(n)
    }

    pub(super) async fn wake_attempts(
        &self,
        q: &AttemptQuery,
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
        let triggers = q.triggers.as_ref().map(|list| {
            format!(
                ",{},",
                list.iter()
                    .map(|t| t.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        });
        let session = q.session.map(|s| s.to_string());
        let task = q.task.map(|t| t.to_string());
        let from_agent = q.from_agent.map(|a| a.to_string());
        // The same rows `count_wake_attempts` counts, newest first.
        let rows = sqlx::query(
            "SELECT id, kind, trigger, task_id, session_id, from_agent_id, runner_id, run_id,
                    outcome, detail, pr_url, created_at
               FROM wake_attempts
              WHERE kind = ? AND outcome = ? AND created_at >= ?
                AND (? IS NULL OR session_id = ?)
                AND (? IS NULL OR task_id = ?)
                AND (? IS NULL
                     OR COALESCE((SELECT merged_into FROM agents WHERE id = from_agent_id),
                                 from_agent_id)
                        = COALESCE((SELECT merged_into FROM agents WHERE id = ?), ?))
                AND (? IS NULL OR instr(?, ',' || trigger || ',') > 0)
                AND (NOT ? OR detail IS NULL OR detail <> 'coalesced')
              ORDER BY created_at DESC, id DESC
              LIMIT ?",
        )
        .bind(q.kind.as_str())
        .bind(q.outcome.as_str())
        .bind(ts::enc(q.since))
        .bind(&session)
        .bind(&session)
        .bind(&task)
        .bind(&task)
        .bind(&from_agent)
        .bind(&from_agent)
        .bind(&from_agent)
        .bind(&triggers)
        .bind(&triggers)
        .bind(q.per_prompt)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(attempt_from).collect()
    }

    pub(super) async fn project_wake_attempts(
        &self,
        project: ProjectId,
        triggers: &[crate::domain::WakeTrigger],
        limit: u32,
    ) -> StoreResult<Vec<WakeAttempt>> {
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
               JOIN tasks t ON t.id = w.task_id
              WHERE w.kind = ? AND w.outcome = ? AND t.project_id = ?
                AND instr(?, ',' || w.trigger || ',') > 0
              ORDER BY w.created_at DESC, w.id DESC
              LIMIT ?",
        )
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
        let in_scope = self.db.scope();
        let key = task
            .request_dedupe_key
            .as_deref()
            .ok_or_else(|| StoreError::Corrupt(format!("request {} has no dedupe key", task.id)))?;
        let mut tx = self.db.write().await?;
        // BEGIN IMMEDIATE takes the write lock first, so concurrent requests see one another.
        // Project, sender and chain ids resolve through merges under it, so the caps count
        // the surviving agent's and project's requests.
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
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?")
                    .bind(parent.to_string())
                    .fetch_optional(&mut *tx)
                    .await?;
            if status.as_deref() == Some("planning") {
                tx.commit().await?;
                return Ok(RequestInsert::ParentPlanning);
            }
        }
        write_task_rows(&mut tx, in_scope, task, &[], token, event, first_message).await?;
        tx.commit().await?;
        Ok(RequestInsert::Inserted)
    }

    // ---- receiver leases (harness adapters, step 1b) ----

    pub(super) async fn claim_receiver(&self, c: ClaimReceiver) -> StoreResult<ReceiverClaim> {
        let mut tx = self.db.write().await?;
        // The WHERE clause is the rule: no lease, an expired one, our own, or a takeover.
        let won = sqlx::query_scalar::<_, String>(
            "UPDATE sessions SET receiver_id = ?1, receiver_until = ?2
              WHERE id = ?3
                AND (receiver_id IS NULL OR receiver_until IS NULL OR receiver_until <= ?4
                     OR receiver_id = ?1 OR ?5)
             RETURNING receiver_until",
        )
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
                let row =
                    sqlx::query("SELECT receiver_id, receiver_until FROM sessions WHERE id = ?")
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
        let mut tx = self.db.write().await?;
        let done =
            sqlx::query("UPDATE sessions SET receiver_until = ? WHERE id = ? AND receiver_id = ?")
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
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET receiver_id = NULL, receiver_until = NULL,
                    wake_channel = CASE WHEN wake_channel = 'monitor' THEN 'none'
                                        ELSE wake_channel END
              WHERE id = ? AND receiver_id = ?",
        )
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
        let row = sqlx::query(
            "SELECT receiver_id, receiver_until FROM sessions
              WHERE id = ? AND receiver_id IS NOT NULL AND receiver_until IS NOT NULL",
        )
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
}
