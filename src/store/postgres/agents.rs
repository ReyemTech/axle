//! Agents and their sessions.

use time::OffsetDateTime;

use crate::domain::{Agent, AgentId, ProjectId, Session, SessionId, TokenId};
use crate::store::{
    CapabilityProfile, HarnessModels, ReportedModel, SessionPrune, SessionSkill, StoreError,
    StoreResult,
};
use sqlx::Row;

use super::PostgresStore;
use super::common::{agent_from, begin, live_project, session_from};

impl PostgresStore {
    pub(super) async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent> {
        // Read first: an agent already registered (every call after first contact) is
        // returned without a write transaction. The read is the write path's final select,
        // on the same live project, so it returns exactly what that path would.
        let existing = sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE project_id IS NOT DISTINCT FROM (CASE WHEN $1::uuid IS NULL THEN NULL
                     ELSE COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1) END)
               AND host = $2 AND harness = $3",
        )
        .bind(project.map(|p| p.as_uuid()))
        .bind(host)
        .bind(harness)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        if let Some(row) = existing {
            return agent_from(&row, "");
        }
        let id = AgentId::new().as_uuid();
        let mut tx = begin(&self.db).await?;
        // A home project retired by a merge resolves to the project it moved into.
        let project = match project {
            Some(p) => Some(live_project(&mut tx, p).await?.as_uuid()),
            None => None,
        };
        let inserted = sqlx::query(
            "INSERT INTO agents (id, project_id, host, harness, created_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT ON CONSTRAINT agents_identity DO NOTHING",
        )
        .bind(id)
        .bind(project)
        .bind(host)
        .bind(harness)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if inserted && project.is_some() {
            sqlx::query(
                "INSERT INTO agent_cursors (agent_id, project_id, acked_seq, updated_at)
                 VALUES ($1, $2, (SELECT COALESCE(MAX(seq), 0) FROM messages), $3)",
            )
            .bind(id)
            .bind(project)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        let row = sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE project_id IS NOT DISTINCT FROM $1 AND host = $2 AND harness = $3",
        )
        .bind(project)
        .bind(host)
        .bind(harness)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        agent_from(&row, "")
    }

    pub(super) async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>> {
        // An agent folded away by a project merge resolves to the one it was folded into.
        sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE id = COALESCE((SELECT merged_into FROM agents WHERE id = $1), $1)",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(|row| agent_from(row, ""))
        .transpose()
    }

    pub(super) async fn agent_capabilities(
        &self,
        id: AgentId,
    ) -> StoreResult<Option<CapabilityProfile>> {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT capabilities_json::text FROM agents WHERE id = $1")
                .bind(id.as_uuid())
                .fetch_optional(&mut *self.db.read().await?)
                .await?;
        Ok(stored.as_deref().map(CapabilityProfile::from_stored))
    }

    pub(super) async fn set_agent_capabilities(
        &self,
        id: AgentId,
        profile: &CapabilityProfile,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let updated = sqlx::query("UPDATE agents SET capabilities_json = $2::jsonb WHERE id = $1")
            .bind(id.as_uuid())
            .bind(profile.to_stored())
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(updated)
    }

    pub(super) async fn put_agent_models(
        &self,
        agent: AgentId,
        models: &[ReportedModel],
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let json = serde_json::to_value(models)
            .map_err(|e| StoreError::Corrupt(format!("models: {e}")))?;
        let mut tx = self.db.write().await?;
        sqlx::query("UPDATE agents SET models = $2, models_at = $3 WHERE id = $1")
            .bind(agent.as_uuid())
            .bind(json)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn reported_models(&self) -> StoreResult<Vec<HarnessModels>> {
        let rows = sqlx::query(
            "SELECT DISTINCT ON (host, harness) host, harness, models, models_at FROM agents
             WHERE models IS NOT NULL
             ORDER BY host, harness, models_at DESC",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                let models: serde_json::Value = row.try_get("models")?;
                Ok(HarnessModels {
                    host: row.try_get("host")?,
                    harness: row.try_get("harness")?,
                    models: serde_json::from_value(models).unwrap_or_default(),
                    reported_at: row.try_get("models_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE merged_into IS NULL
             ORDER BY created_at DESC, id DESC LIMIT $1",
        )
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| agent_from(row, ""))
        .collect()
    }

    pub(super) async fn create_session(
        &self,
        id: SessionId,
        agent: AgentId,
        token: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<Session> {
        // Read first: a session already registered (every call after first contact) is
        // returned as is, which is what the insert below (a no-op on a known id) returns.
        if let Some(session) = self.get_session(id).await? {
            return Ok(session);
        }
        // Under `MERGE_LOCK` shared, so a merge cannot commit between the resolution and
        // the insert (it would not see this row to move it).
        let mut tx = begin(&self.db).await?;
        let inserted = sqlx::query(
            // An agent folded away by a merge (between the caller's lookup and this
            // insert) never gets a new session: it goes to the agent it was folded into.
            "INSERT INTO sessions
                 (id, agent_id, token_id, started_at, last_heartbeat_at, last_tool_call_at)
             VALUES ($1, COALESCE((SELECT merged_into FROM agents WHERE id = $2), $2),
                     $3, $4, $4, $4)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.as_uuid())
        .bind(agent.as_uuid())
        .bind(token.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // Only a new session can be a fleet run's: the first one its run token creates.
        if inserted == 1 {
            super::fleet::bind_session_in(&mut tx, token, id, now).await?;
        }
        tx.commit().await?;
        self.get_session(id)
            .await?
            .ok_or(StoreError::NotFound("session"))
    }

    pub(super) async fn touch_heartbeat(
        &self,
        id: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET last_heartbeat_at = $1, hidden_at = NULL WHERE id = $2",
        )
        .bind(now)
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    pub(super) async fn set_session_bundle_rev(&self, id: SessionId, rev: &str) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query("UPDATE sessions SET bundle_rev = $1 WHERE id = $2")
            .bind(rev)
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    pub(super) async fn record_session_skill(&self, x: &SessionSkill) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO session_skills
                 (session_id, source, name, commit_sha, digest, served_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (scope_id, session_id, source, name, commit_sha) DO NOTHING",
        )
        .bind(x.session.as_uuid())
        .bind(&x.source)
        .bind(&x.name)
        .bind(&x.commit)
        .bind(&x.digest)
        .bind(x.served_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn session_skills(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<SessionSkill>> {
        let ids: Vec<uuid::Uuid> = sessions.iter().map(|s| s.as_uuid()).collect();
        let rows = sqlx::query(
            "SELECT session_id, source, name, commit_sha, digest, served_at FROM session_skills
              WHERE session_id = ANY($1) ORDER BY served_at, source, name",
        )
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(SessionSkill {
                    session: r.try_get::<uuid::Uuid, _>("session_id")?.into(),
                    source: r.try_get("source")?,
                    name: r.try_get("name")?,
                    commit: r.try_get("commit_sha")?,
                    digest: r.try_get("digest")?,
                    served_at: r.try_get("served_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn touch_tool_call(
        &self,
        id: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET last_tool_call_at = $1, last_heartbeat_at = $1, hidden_at = NULL
             WHERE id = $2",
        )
        .bind(now)
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    pub(super) async fn get_sessions(&self, ids: &[SessionId]) -> StoreResult<Vec<Session>> {
        let ids: Vec<uuid::Uuid> = ids.iter().map(|i| i.as_uuid()).collect();
        sqlx::query(concat!(
            "SELECT ",
            session_cols!(),
            " FROM sessions s WHERE s.id = ANY($1)"
        ))
        .bind(&ids)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(session_from)
        .collect()
    }

    pub(super) async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        sqlx::query(concat!(
            "SELECT ",
            session_cols!(),
            " FROM sessions s WHERE s.id = $1"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(session_from)
        .transpose()
    }

    pub(super) async fn list_sessions(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        let sql = concat!(
            "SELECT ",
            session_cols!(),
            ", a.id AS a_id, a.project_id AS a_project_id, a.host AS a_host,
                    a.harness AS a_harness, a.created_at AS a_created_at
             FROM sessions s JOIN agents a ON a.id = s.agent_id
             WHERE ($1::uuid IS NULL OR a.project_id = $1) AND a.merged_into IS NULL
               AND s.hidden_at IS NULL
             ORDER BY s.started_at, s.id"
        );
        sqlx::query(sql)
            .bind(project.map(|p| p.as_uuid()))
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    pub(super) async fn list_live_sessions(
        &self,
        since: OffsetDateTime,
    ) -> StoreResult<Vec<(Agent, Session)>> {
        // The scope is named, as well as enforced by row-level security, so the planner can
        // range over `sessions_heartbeat` (`scope_id`, `last_heartbeat_at`).
        let sql = concat!(
            "SELECT ",
            session_cols!(),
            ", a.id AS a_id, a.project_id AS a_project_id, a.host AS a_host,
                    a.harness AS a_harness, a.created_at AS a_created_at
             FROM sessions s JOIN agents a ON a.id = s.agent_id
             WHERE s.scope_id = axl_current_scope() AND s.last_heartbeat_at >= $1
               AND a.merged_into IS NULL AND s.hidden_at IS NULL
             ORDER BY s.started_at, s.id"
        );
        sqlx::query(sql)
            .bind(since)
            .fetch_all(&mut *self.db.read().await?)
            .await?
            .iter()
            .map(|row| Ok((agent_from(row, "a_")?, session_from(row)?)))
            .collect()
    }

    pub(super) async fn prune_idle_sessions(
        &self,
        hide_before: OffsetDateTime,
        purge_before: OffsetDateTime,
        now: OffsetDateTime,
    ) -> StoreResult<SessionPrune> {
        let mut tx = begin(&self.db).await?;
        let hidden = sqlx::query(concat!(
            "UPDATE sessions AS s SET hidden_at = $1
              WHERE s.scope_id = axl_current_scope() AND s.hidden_at IS NULL
                AND s.started_at < $2 AND s.last_heartbeat_at < $2
                AND s.last_tool_call_at < $2 AND ",
            empty_session!()
        ))
        .bind(now)
        .bind(hide_before)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // Locked, and re-checked by the lock: a session that heartbeats first is skipped, and
        // one that heartbeats after waits and then finds itself gone (and registers again).
        let doomed: Vec<uuid::Uuid> = sqlx::query_scalar(concat!(
            "SELECT s.id FROM sessions AS s
              WHERE s.scope_id = axl_current_scope() AND s.hidden_at IS NOT NULL
                AND s.started_at < $1 AND s.last_heartbeat_at < $1
                AND s.last_tool_call_at < $1
                AND NOT EXISTS (SELECT 1 FROM usage_records u WHERE u.session_id = s.id)
                -- The newest session of its (agent, token) carries that machine's host name
                -- (`host_uses`): kept while the name is reserved (`HOST_RECENT`), and for
                -- good on an agent a rename folded an old host name into.
                AND NOT (
                    NOT EXISTS (SELECT 1 FROM sessions n
                                 WHERE n.scope_id = s.scope_id AND n.agent_id = s.agent_id
                                   AND n.token_id = s.token_id AND n.id <> s.id
                                   AND (n.last_heartbeat_at > s.last_heartbeat_at
                                        OR (n.last_heartbeat_at = s.last_heartbeat_at
                                            AND n.id > s.id)))
                    AND (s.last_heartbeat_at >= $2
                         OR EXISTS (SELECT 1 FROM agents f JOIN agents a ON a.id = f.merged_into
                                     WHERE f.scope_id = s.scope_id AND f.merged_into = s.agent_id
                                       AND f.host <> a.host)))
                AND ",
            empty_session!(),
            " FOR UPDATE OF s"
        ))
        .bind(purge_before)
        .bind(now - crate::store::HOST_RECENT)
        .fetch_all(&mut *tx)
        .await?;
        if !doomed.is_empty() {
            for sql in [
                "DELETE FROM session_tools WHERE session_id = ANY($1)",
                "DELETE FROM session_skills WHERE session_id = ANY($1)",
                "DELETE FROM session_runtime WHERE session_id = ANY($1)",
                "DELETE FROM session_limit_accounts WHERE session_id = ANY($1)",
                "DELETE FROM wake_attempts WHERE session_id = ANY($1)",
                "UPDATE account_limits SET session_id = NULL WHERE session_id = ANY($1)",
                "DELETE FROM sessions WHERE id = ANY($1)",
            ] {
                sqlx::query(sql).bind(&doomed).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
        Ok(SessionPrune {
            hidden,
            purged: doomed.len() as u64,
        })
    }
}
