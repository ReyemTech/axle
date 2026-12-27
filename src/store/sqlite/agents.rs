//! Agents and their sessions.

use time::OffsetDateTime;

use crate::domain::{Agent, AgentId, ProjectId, Session, SessionId, TokenId};
use crate::store::{
    CapabilityProfile, HarnessModels, ReportedModel, SessionPrune, SessionSkill, StoreError,
    StoreResult,
};
use sqlx::Row;

use super::SqliteStore;
use super::common::{agent_from, live_project, session_from, ts};

impl SqliteStore {
    pub(super) async fn upsert_agent(
        &self,
        project: Option<ProjectId>,
        host: &str,
        harness: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Agent> {
        let in_scope = self.db.scope();
        // Read first: an agent already registered (every call after first contact) is
        // returned without a write transaction. The read is the write path's final select,
        // on the same live project, so it returns exactly what that path would.
        let existing = sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE scope_id = ?1
               AND project_id IS (CASE WHEN ?2 IS NULL THEN NULL ELSE COALESCE(
                     (SELECT merged_into FROM projects WHERE scope_id = ?1 AND id = ?2), ?2)
                   END)
               AND host = ?3 AND harness = ?4",
        )
        .bind(in_scope)
        .bind(project.map(|p| p.to_string()))
        .bind(host)
        .bind(harness)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        if let Some(row) = existing {
            return agent_from(&row, "");
        }
        let id = AgentId::new().to_string();
        let mut tx = self.db.write().await?;
        // A home project retired by a merge resolves to the project it moved into.
        let project = match project {
            Some(p) => Some(live_project(&mut tx, in_scope, p).await?.to_string()),
            None => None,
        };
        let inserted = sqlx::query(
            "INSERT INTO agents (scope_id, id, project_id, host, harness, created_at) VALUES (?1,
                                 ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT DO NOTHING",
        )
        .bind(in_scope)
        .bind(&id)
        .bind(&project)
        .bind(host)
        .bind(harness)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if inserted && project.is_some() {
            sqlx::query(
                "INSERT INTO agent_cursors (scope_id, agent_id, project_id, acked_seq, updated_at)
                 VALUES (?2, ?3, ?4, (SELECT COALESCE(MAX(seq), 0) FROM messages
                   WHERE scope_id = ?1), ?5)",
            )
            .bind(in_scope)
            .bind(in_scope)
            .bind(&id)
            .bind(&project)
            .bind(ts::enc(now))
            .execute(&mut *tx)
            .await?;
        }
        let row = sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE scope_id = ?1 AND project_id IS ?2 AND host = ?3 AND harness = ?4",
        )
        .bind(in_scope)
        .bind(&project)
        .bind(host)
        .bind(harness)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        agent_from(&row, "")
    }

    pub(super) async fn get_agent(&self, id: AgentId) -> StoreResult<Option<Agent>> {
        let in_scope = self.db.scope();
        // An agent folded away by a project merge resolves to the one it was folded into.
        sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE scope_id = ?1 AND id = COALESCE((SELECT merged_into FROM agents
               WHERE scope_id = ?1 AND id = ?2), ?2)",
        )
        .bind(in_scope)
        .bind(id.to_string())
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
        let in_scope = self.db.scope();
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT capabilities_json FROM agents WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        Ok(stored.as_deref().map(CapabilityProfile::from_stored))
    }

    pub(super) async fn set_agent_capabilities(
        &self,
        id: AgentId,
        profile: &CapabilityProfile,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let updated =
            sqlx::query("UPDATE agents SET capabilities_json = ?3 WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(id.to_string())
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
        let in_scope = self.db.scope();
        let json = serde_json::to_string(models)
            .map_err(|e| StoreError::Corrupt(format!("models: {e}")))?;
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE agents SET models = ?3, models_at = ?4 WHERE scope_id = ?1 AND id = ?2",
        )
        .bind(in_scope)
        .bind(agent.to_string())
        .bind(json)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn reported_models(&self) -> StoreResult<Vec<HarnessModels>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT host, harness, models, models_at FROM agents
             WHERE scope_id = ?1 AND models IS NOT NULL
             ORDER BY host, harness, models_at DESC",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut out: Vec<HarnessModels> = Vec::new();
        for row in rows {
            let host: String = row.try_get("host")?;
            let harness: String = row.try_get("harness")?;
            // The newest report of each host and harness comes first.
            if out
                .last()
                .is_some_and(|l| l.host == host && l.harness == harness)
            {
                continue;
            }
            let models: &str = row.try_get("models")?;
            out.push(HarnessModels {
                host,
                harness,
                models: serde_json::from_str(models).unwrap_or_default(),
                reported_at: ts::dec(row.try_get("models_at")?)?,
            });
        }
        Ok(out)
    }

    pub(super) async fn list_agents(&self, limit: u32) -> StoreResult<Vec<Agent>> {
        let in_scope = self.db.scope();
        sqlx::query(
            "SELECT id, project_id, host, harness, created_at FROM agents
             WHERE scope_id = ?1 AND merged_into IS NULL
             ORDER BY created_at DESC, id DESC LIMIT ?2",
        )
        .bind(in_scope)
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
        let in_scope = self.db.scope();
        let now = ts::enc(now);
        // An agent folded away by a merge (between the caller's lookup and this insert)
        // never gets a new session: it goes to the agent it was folded into, in the insert.
        let mut tx = self.db.write().await?;
        let inserted = sqlx::query(
            "INSERT INTO sessions
                 (scope_id, id, agent_id, token_id, started_at, last_heartbeat_at,
                  last_tool_call_at)
             VALUES (?2, ?3, COALESCE((SELECT merged_into FROM agents WHERE scope_id = ?1
               AND id = ?4), ?4),
                     ?5, ?6, ?7, ?8)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(in_scope)
        .bind(in_scope)
        .bind(id.to_string())
        .bind(agent.to_string())
        .bind(token.to_string())
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // Only a new session can be a fleet run's: the first one its run token creates.
        if inserted == 1 {
            super::fleet::bind_session_in(&mut tx, in_scope, token, id, ts::dec(&now)?).await?;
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET last_heartbeat_at = ?2, hidden_at = NULL
             WHERE scope_id = ?1 AND id = ?3",
        )
        .bind(in_scope)
        .bind(ts::enc(now))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    pub(super) async fn touch_tool_call(
        &self,
        id: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let now = ts::enc(now);
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE sessions SET last_tool_call_at = ?2, last_heartbeat_at = ?3, hidden_at = NULL
             WHERE scope_id = ?1 AND id = ?4",
        )
        .bind(in_scope)
        .bind(&now)
        .bind(&now)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("session"));
        }
        Ok(())
    }

    pub(super) async fn get_sessions(&self, ids: &[SessionId]) -> StoreResult<Vec<Session>> {
        let listed = serde_json::to_string(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
            .expect("strings serialize");
        sqlx::query(concat!(
            "SELECT ",
            session_cols!(),
            " FROM sessions s WHERE s.scope_id = ?1
                AND s.id IN (SELECT value FROM json_each(?2))"
        ))
        .bind(self.db.scope())
        .bind(listed)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(session_from)
        .collect()
    }

    pub(super) async fn set_session_bundle_rev(&self, id: SessionId, rev: &str) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let done =
            sqlx::query("UPDATE sessions SET bundle_rev = ?2 WHERE scope_id = ?1 AND id = ?3")
                .bind(self.db.scope())
                .bind(rev)
                .bind(id.to_string())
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
                 (scope_id, session_id, source, name, commit_sha, digest, served_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (scope_id, session_id, source, name, commit_sha) DO NOTHING",
        )
        .bind(self.db.scope())
        .bind(x.session.to_string())
        .bind(&x.source)
        .bind(&x.name)
        .bind(&x.commit)
        .bind(&x.digest)
        .bind(ts::enc(x.served_at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn session_skills(
        &self,
        sessions: &[SessionId],
    ) -> StoreResult<Vec<SessionSkill>> {
        let in_scope = self.db.scope();
        let mut out = Vec::new();
        for s in sessions {
            let rows = sqlx::query(
                "SELECT source, name, commit_sha, digest, served_at FROM session_skills
                  WHERE scope_id = ?1 AND session_id = ?2 ORDER BY served_at, source, name",
            )
            .bind(in_scope)
            .bind(s.to_string())
            .fetch_all(&mut *self.db.read().await?)
            .await?;
            for r in rows {
                let at: String = r.try_get("served_at")?;
                out.push(SessionSkill {
                    session: *s,
                    source: r.try_get("source")?,
                    name: r.try_get("name")?,
                    commit: r.try_get("commit_sha")?,
                    digest: r.try_get("digest")?,
                    served_at: ts::dec(&at)?,
                });
            }
        }
        Ok(out)
    }

    pub(super) async fn get_session(&self, id: SessionId) -> StoreResult<Option<Session>> {
        sqlx::query(concat!(
            "SELECT ",
            session_cols!(),
            " FROM sessions s WHERE s.scope_id = ?1 AND s.id = ?2"
        ))
        .bind(self.db.scope())
        .bind(id.to_string())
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
             FROM sessions s JOIN agents a ON a.scope_id = ?1 AND a.id = s.agent_id
             WHERE s.scope_id = ?1 AND (?2 IS NULL OR a.project_id = ?2)
               AND a.merged_into IS NULL AND s.hidden_at IS NULL
             ORDER BY s.started_at, s.id"
        );
        let project = project.map(|p| p.to_string());
        sqlx::query(sql)
            .bind(self.db.scope())
            .bind(&project)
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
        let sql = concat!(
            "SELECT ",
            session_cols!(),
            ", a.id AS a_id, a.project_id AS a_project_id, a.host AS a_host,
                    a.harness AS a_harness, a.created_at AS a_created_at
             FROM sessions s JOIN agents a ON a.scope_id = ?1 AND a.id = s.agent_id
             WHERE s.scope_id = ?1 AND s.last_heartbeat_at >= ?2
               AND a.merged_into IS NULL AND s.hidden_at IS NULL
             ORDER BY s.started_at, s.id"
        );
        sqlx::query(sql)
            .bind(self.db.scope())
            .bind(ts::enc(since))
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let hidden = sqlx::query(concat!(
            "UPDATE sessions AS s SET hidden_at = ?2
              WHERE s.scope_id = ?1 AND s.hidden_at IS NULL
                AND s.started_at < ?3 AND s.last_heartbeat_at < ?3
                AND s.last_tool_call_at < ?3 AND ",
            empty_session!()
        ))
        .bind(in_scope)
        .bind(ts::enc(now))
        .bind(ts::enc(hide_before))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // The write transaction is the only writer, so the candidates stay empty and dead
        // until it commits.
        let doomed: Vec<String> = sqlx::query_scalar(concat!(
            "SELECT s.id FROM sessions AS s
              WHERE s.scope_id = ?1 AND s.hidden_at IS NOT NULL
                AND s.started_at < ?2 AND s.last_heartbeat_at < ?2
                AND s.last_tool_call_at < ?2
                AND NOT EXISTS (SELECT 1 FROM usage_records u
                                 WHERE u.scope_id = ?1 AND u.session_id = s.id)
                -- The newest session of its (agent, token) carries that machine's host name
                -- (`host_uses`): kept while the name is reserved (`HOST_RECENT`), and for
                -- good on an agent a rename folded an old host name into.
                AND NOT (
                    NOT EXISTS (SELECT 1 FROM sessions n
                                 WHERE n.scope_id = ?1 AND n.agent_id = s.agent_id
                                   AND n.token_id = s.token_id AND n.id <> s.id
                                   AND (n.last_heartbeat_at > s.last_heartbeat_at
                                        OR (n.last_heartbeat_at = s.last_heartbeat_at
                                            AND n.id > s.id)))
                    AND (s.last_heartbeat_at >= ?3
                         OR EXISTS (SELECT 1 FROM agents f
                                       JOIN agents a ON a.scope_id = ?1 AND a.id = f.merged_into
                                     WHERE f.scope_id = ?1 AND f.merged_into = s.agent_id
                                       AND f.host <> a.host)))
                AND ",
            empty_session!()
        ))
        .bind(in_scope)
        .bind(ts::enc(purge_before))
        .bind(ts::enc(now - crate::store::HOST_RECENT))
        .fetch_all(&mut *tx)
        .await?;
        for id in &doomed {
            for sql in [
                "DELETE FROM session_tools WHERE scope_id = ?1 AND session_id = ?2",
                "DELETE FROM session_skills WHERE scope_id = ?1 AND session_id = ?2",
                "DELETE FROM session_runtime WHERE scope_id = ?1 AND session_id = ?2",
                "DELETE FROM session_limit_accounts WHERE scope_id = ?1 AND session_id = ?2",
                "DELETE FROM wake_attempts WHERE scope_id = ?1 AND session_id = ?2",
                "UPDATE account_limits SET session_id = NULL WHERE scope_id = ?1 AND session_id = ?2",
                "DELETE FROM sessions WHERE scope_id = ?1 AND id = ?2",
            ] {
                sqlx::query(sql)
                    .bind(in_scope)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(SessionPrune {
            hidden,
            purged: doomed.len() as u64,
        })
    }
}
