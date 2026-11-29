//! Machine names: which token reports which host, and `rename_host`.

use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{AgentId, ProjectId, TokenId};
use crate::store::{HostRename, HostUse, RenamedAgent, StoreResult};

use super::SqliteStore;
use super::common::{BEGIN_WRITE, materialize_for, ts, uuid_of};

/// The agent rows a rename starts from: live agents with a session of `token` (`?1`) whose
/// host is not already `to` (`?2`), each with whether another live token's sessions on it
/// overlap this token's (`shared`). Sequential tokens (a re-login on the same machine) do
/// not overlap: the other token's last heartbeat is before this token's first session; and a
/// token this one replaced (`replaced_by`) is the same machine even while its bridges run.
const RENAME_SOURCES: &str = "
    SELECT a.id, a.project_id, a.host, a.harness,
           EXISTS (SELECT 1 FROM sessions o JOIN tokens t ON t.id = o.token_id
                    WHERE o.agent_id = a.id AND o.token_id <> ?1 AND t.revoked_at IS NULL
                      AND t.replaced_by IS NOT ?1
                      AND o.last_heartbeat_at >= (SELECT MIN(m.started_at) FROM sessions m
                                                   WHERE m.agent_id = a.id
                                                     AND m.token_id = ?1)) AS shared
      FROM agents a
     WHERE a.merged_into IS NULL AND a.host <> ?2
       AND EXISTS (SELECT 1 FROM sessions s WHERE s.agent_id = a.id AND s.token_id = ?1)
     ORDER BY a.created_at, a.id";

/// The agent `(project, to, harness)` should fold into, creating it when there is none.
/// A row folded into `from` (renaming back to an earlier name) is revived; a row folded
/// elsewhere resolves to the agent it was folded into.
async fn rename_target(
    c: &mut SqliteConnection,
    from: &str,
    project: Option<&str>,
    to: &str,
    harness: &str,
    now: OffsetDateTime,
) -> StoreResult<String> {
    let row = sqlx::query(
        "SELECT id, merged_into FROM agents WHERE project_id IS ?1 AND host = ?2 AND harness = ?3",
    )
    .bind(project)
    .bind(to)
    .bind(harness)
    .fetch_optional(&mut *c)
    .await?;
    let cursor = "INSERT INTO agent_cursors (agent_id, project_id, acked_seq, updated_at)
                  VALUES (?1, ?2, (SELECT COALESCE(MAX(seq), 0) FROM messages), ?3)
                  ON CONFLICT DO NOTHING";
    let Some(row) = row else {
        let id = AgentId::new().to_string();
        sqlx::query(
            "INSERT INTO agents (id, project_id, host, harness, created_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(project)
        .bind(to)
        .bind(harness)
        .bind(ts::enc(now))
        .execute(&mut *c)
        .await?;
        if project.is_some() {
            sqlx::query(cursor)
                .bind(&id)
                .bind(project)
                .bind(ts::enc(now))
                .execute(&mut *c)
                .await?;
        }
        return Ok(id);
    };
    let id: String = row.try_get("id")?;
    let merged: Option<String> = row.try_get("merged_into")?;
    match merged {
        None => Ok(id),
        Some(m) if m == from => {
            // Renaming back: the old row comes back to life (its folded id was `from`'s
            // survivor), starting after the newest message like a new agent.
            sqlx::query("UPDATE agents SET merged_into = NULL WHERE id = ?")
                .bind(&id)
                .execute(&mut *c)
                .await?;
            if project.is_some() {
                sqlx::query(cursor)
                    .bind(&id)
                    .bind(project)
                    .bind(ts::enc(now))
                    .execute(&mut *c)
                    .await?;
            }
            Ok(id)
        }
        Some(m) => Ok(m),
    }
}

/// After a fold, the renamed agent's own mail (sent by `from`, or by agents folded into it
/// before) would show up as unread for `target`: a fold is normally of two different
/// agents, but a rename is one agent under a new name. Each such message gets an acked
/// receipt for `target`, so its inbox stays what it was.
async fn ack_own_mail(
    c: &mut SqliteConnection,
    target: &str,
    own: &[String],
    now: OffsetDateTime,
) -> StoreResult<()> {
    for sender in own {
        sqlx::query(concat!(
            "INSERT INTO message_recipients
                 (message_id, recipient_agent_id, delivered_at, read_at, acked_at)
             SELECT m.id, ?1, ?3, ?3, ?3 FROM messages m
              WHERE m.from_agent_id = ?2 AND ",
            pending_messages!(),
            " ON CONFLICT DO NOTHING"
        ))
        .bind(target)
        .bind(sender)
        .bind(ts::enc(now))
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

impl SqliteStore {
    pub(super) async fn host_uses(&self, since: OffsetDateTime) -> StoreResult<Vec<HostUse>> {
        sqlx::query(
            "SELECT a.host AS host, s.token_id AS token_id,
                    MAX(s.last_heartbeat_at) AS last_seen, 0 AS renamed, NULL AS renamed_to
               FROM sessions s
               JOIN agents a ON a.id = s.agent_id
               JOIN tokens t ON t.id = s.token_id
              WHERE a.merged_into IS NULL AND t.revoked_at IS NULL
                AND s.last_heartbeat_at >= ?1
              GROUP BY a.host, s.token_id
             UNION ALL
             SELECT f.host AS host, s.token_id AS token_id,
                    MAX(s.last_heartbeat_at) AS last_seen, 1 AS renamed, a.host AS renamed_to
               FROM agents f
               JOIN agents a ON a.id = f.merged_into
               JOIN sessions s ON s.agent_id = a.id
              WHERE f.host <> a.host
              GROUP BY f.host, s.token_id, a.host
             ORDER BY host, last_seen DESC, token_id",
        )
        .bind(ts::enc(since))
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|row| {
            Ok(HostUse {
                host: row.try_get("host")?,
                token: uuid_of(row.try_get("token_id")?)?,
                last_seen: ts::dec(row.try_get("last_seen")?)?,
                renamed_from: row.try_get::<i64, _>("renamed")? == 1,
                renamed_to: row.try_get("renamed_to")?,
            })
        })
        .collect()
    }

    pub(super) async fn rename_host(
        &self,
        token: TokenId,
        to: &str,
        now: OffsetDateTime,
    ) -> StoreResult<HostRename> {
        let token = token.to_string();
        // One write transaction: SQLite's single write lock is taken up front, so no other
        // write lands between reading the sources and folding them.
        let mut tx = self.pool.begin_with(BEGIN_WRITE).await?;
        let sources = sqlx::query(RENAME_SOURCES)
            .bind(&token)
            .bind(to)
            .fetch_all(&mut *tx)
            .await?;
        let mut out = HostRename::default();
        let mut folded_projects: Vec<(String, String)> = Vec::new();
        let mut old_hosts: Vec<String> = Vec::new();
        for row in sources {
            let from: String = row.try_get("id")?;
            let project: Option<String> = row.try_get("project_id")?;
            let host: String = row.try_get("host")?;
            old_hosts.push(host.clone());
            let harness: String = row.try_get("harness")?;
            let shared = row.try_get::<i64, _>("shared")? == 1;
            let target =
                rename_target(&mut tx, &from, project.as_deref(), to, &harness, now).await?;
            // Due mail becomes receipts while each agent is still a separate recipient (see
            // `merge_project`): the fold moves cursors and ownership.
            materialize_for(&mut tx, Some(&from)).await?;
            materialize_for(&mut tx, Some(&target)).await?;
            if shared {
                // Only this machine's live state moves: its claims, then its sessions.
                for sql in [
                    "UPDATE tasks SET owner_agent_id = ?2
                      WHERE owner_agent_id = ?1
                        AND owner_session_id IN (SELECT id FROM sessions
                                                  WHERE agent_id = ?1 AND token_id = ?3)",
                    "UPDATE sessions SET agent_id = ?2 WHERE agent_id = ?1 AND token_id = ?3",
                ] {
                    sqlx::query(sql)
                        .bind(&from)
                        .bind(&target)
                        .bind(&token)
                        .execute(&mut *tx)
                        .await?;
                }
            } else {
                let mut own: Vec<String> =
                    sqlx::query_scalar("SELECT id FROM agents WHERE merged_into = ?")
                        .bind(&from)
                        .fetch_all(&mut *tx)
                        .await?;
                own.push(from.clone());
                for sql in [
                    // The old id (and ids folded into it) resolve to the new agent, so the
                    // old label keeps working; history keeps the old id.
                    "UPDATE agents SET merged_into = ?2
                      WHERE (id = ?1 OR merged_into = ?1) AND id <> ?2",
                    "UPDATE sessions SET agent_id = ?2 WHERE agent_id = ?1",
                    "UPDATE tasks SET owner_agent_id = ?2 WHERE owner_agent_id = ?1",
                    "UPDATE tasks SET created_by_agent_id = ?2 WHERE created_by_agent_id = ?1",
                    "DELETE FROM agent_cursors WHERE agent_id = ?1",
                ] {
                    sqlx::query(sql)
                        .bind(&from)
                        .bind(&target)
                        .execute(&mut *tx)
                        .await?;
                }
                ack_own_mail(&mut tx, &target, &own, now).await?;
                if let Some(p) = &project {
                    folded_projects.push((p.clone(), host.clone()));
                }
            }
            out.agents.push(RenamedAgent {
                from: uuid_of(&from)?,
                to: uuid_of(&target)?,
                shared,
            });
        }
        folded_projects.sort();
        folded_projects.dedup();
        for (project, old) in folded_projects {
            out.local_projects += move_local_project(&mut tx, &project, &old, to, now).await?;
        }
        record_aliases(&mut tx, &token, &old_hosts, to, now).await?;
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn host_alias(
        &self,
        token: TokenId,
        host: &str,
    ) -> StoreResult<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT to_host FROM host_aliases WHERE token_id = ? AND host = ?")
                .bind(token.to_string())
                .bind(host)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub(super) async fn replace_token(&self, old: TokenId, new_hash: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE tokens SET replaced_by = (SELECT n.id FROM tokens n WHERE n.hash = ?2)
              WHERE id = ?1 AND replaced_by IS NULL
                AND EXISTS (SELECT 1 FROM tokens n WHERE n.hash = ?2 AND n.id <> ?1)",
        )
        .bind(old.to_string())
        .bind(new_hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// After a rename, every old name of machine `token` (these, and earlier ones) maps to `to`;
/// `to` itself is no alias (renaming back).
async fn record_aliases(
    c: &mut SqliteConnection,
    token: &str,
    old_hosts: &[String],
    to: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query("UPDATE host_aliases SET to_host = ?2 WHERE token_id = ?1")
        .bind(token)
        .bind(to)
        .execute(&mut *c)
        .await?;
    for host in old_hosts {
        sqlx::query(
            "INSERT INTO host_aliases (token_id, host, to_host, created_at) VALUES (?, ?, ?, ?)
             ON CONFLICT (token_id, host) DO UPDATE SET to_host = excluded.to_host",
        )
        .bind(token)
        .bind(host)
        .bind(to)
        .bind(ts::enc(now))
        .execute(&mut *c)
        .await?;
    }
    sqlx::query("DELETE FROM host_aliases WHERE token_id = ? AND host = ?")
        .bind(token)
        .bind(to)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// The `projects` rows `move_local_project` moves (`?1` project, `?2` old host, `?3` new).
macro_rules! movable_local {
    () => {
        "id = ?1 AND local_host = ?2 AND merged_into IS NULL
         AND NOT EXISTS (SELECT 1 FROM agents g
                          WHERE g.project_id = ?1 AND g.host = ?2 AND g.merged_into IS NULL)
         AND NOT EXISTS (SELECT 1 FROM projects q
                          WHERE q.local_host = ?3 AND q.local_folder = projects.local_folder)"
    };
}

/// A local project of the old host whose agents there all moved follows them to `to`: its
/// `(host, folder)` becomes `(to, folder)`, so the renamed bridge finds it, and an alias keeps
/// the old `(host, folder)` resolving. Skipped when `to` already has a project for the folder.
async fn move_local_project(
    c: &mut SqliteConnection,
    project: &str,
    old: &str,
    to: &str,
    now: OffsetDateTime,
) -> StoreResult<u32> {
    sqlx::query(concat!(
        "INSERT INTO project_aliases (id, key, project_id, local_host, local_folder, created_at)
         SELECT ?4, key, id, local_host, local_folder, ?5 FROM projects WHERE ",
        movable_local!()
    ))
    .bind(project)
    .bind(old)
    .bind(to)
    .bind(ProjectId::new().to_string())
    .bind(ts::enc(now))
    .execute(&mut *c)
    .await?;
    let moved = sqlx::query(concat!(
        "UPDATE projects SET local_host = ?3 WHERE ",
        movable_local!()
    ))
    .bind(project)
    .bind(old)
    .bind(to)
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok(moved as u32)
}
