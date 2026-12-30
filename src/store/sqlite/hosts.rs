//! Machine names: which token reports which host, and `rename_host`.

use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{AgentId, ProjectId, TokenId};
use crate::store::{
    HostRelease, HostRename, HostUse, ReleaseBlock, RenamedAgent, StoreError, StoreResult,
    machine_of,
};

use super::SqliteStore;
use super::common::{materialize_for, ts, uuid_of};

/// The project `local_project` finds for (host `$h`, folder `$f`), as an SQL expression: the
/// live local project, else the newest folder alias to a still-local project, else the newest
/// folder alias of any kind (an adoption's), in scope `?1`. As `Store::local_route_is_mine`.
macro_rules! local_route {
    ($h:literal, $f:literal) => {
        concat!(
            "COALESCE(
                (SELECT p.id FROM projects p
                  WHERE p.scope_id = ?1 AND p.local_host = ",
            $h,
            " AND p.local_folder = ",
            $f,
            "
                    AND p.merged_into IS NULL),
                (SELECT x.project_id FROM project_aliases x
                   JOIN projects p ON p.scope_id = ?1 AND p.id = x.project_id
                  WHERE x.scope_id = ?1 AND x.local_host = ",
            $h,
            " AND x.local_folder = ",
            $f,
            "
                    AND p.merged_into IS NULL AND p.local_folder IS NOT NULL
                  ORDER BY x.created_at DESC, x.id DESC LIMIT 1),
                (SELECT x.project_id FROM project_aliases x
                  WHERE x.scope_id = ?1 AND x.local_host = ",
            $h,
            " AND x.local_folder = ",
            $f,
            "
                  ORDER BY x.created_at DESC, x.id DESC LIMIT 1))"
        )
    };
}

/// A rename's reservation of a name, as an SQL `FROM … WHERE` fragment: an agent `f` folded
/// into an agent `a` under another name (so `f.host` still leads to `a`), with each session `s`
/// on `a`, whenever and whoever (a revoked token's too: the name still resolves). The one
/// definition of whose reservation it is: a machine's own (only while every `s` is of its token
/// family, which `rename_host` revives when renaming back) or another machine's (some `s` is
/// of a token outside that family, which `release_host` releases). `host_uses` reports it per
/// `(f.host, s.token_id)`, and `HostService::clash` drops the asking machine's tokens.
/// `?1` is the scope.
macro_rules! reservation {
    () => {
        "agents f
           JOIN agents a ON a.scope_id = ?1 AND a.id = f.merged_into
           JOIN sessions s ON s.scope_id = ?1 AND s.agent_id = a.id
          WHERE f.scope_id = ?1 AND f.host <> a.host"
    };
}

/// The machine's tokens (`?2`, a JSON array: the token and every token it replaced, see
/// `machine_family`), as a subquery.
macro_rules! family {
    () => {
        "(SELECT value FROM json_each(?2))"
    };
}

/// The agent rows a rename starts from, in scope `?1`: live agents with a session of the
/// machine (`?2`) whose host is not already `to` (`?3`), each with whether another live
/// token's sessions on it overlap the machine's (`shared`). The machine's own tokens (a
/// re-login's) never count as another machine, and another token whose last heartbeat is
/// before the machine's first session there does not overlap.
const RENAME_SOURCES: &str = concat!(
    "SELECT a.id, a.project_id, a.host, a.harness,
            EXISTS (SELECT 1 FROM sessions o JOIN tokens t ON t.id = o.token_id
                     WHERE o.scope_id = ?1 AND o.agent_id = a.id AND t.revoked_at IS NULL
                       AND o.token_id NOT IN ",
    family!(),
    "                  AND o.last_heartbeat_at >= (SELECT MIN(m.started_at) FROM sessions m
                                                    WHERE m.scope_id = ?1 AND m.agent_id = a.id
                                                      AND m.token_id IN ",
    family!(),
    ")) AS shared
       FROM agents a
      WHERE a.scope_id = ?1 AND a.merged_into IS NULL AND a.host <> ?3
        AND EXISTS (SELECT 1 FROM sessions s
                     WHERE s.scope_id = ?1 AND s.agent_id = a.id AND s.token_id IN ",
    family!(),
    ")
      ORDER BY a.created_at, a.id"
);

/// Every token of the machine `token` belongs to: its newest token (following
/// `replaced_by`) and every token that chain replaced. A re-login's bridges still run on the
/// older tokens, so a rename moves their sessions too.
pub(super) async fn machine_family(
    c: &mut SqliteConnection,
    token: TokenId,
) -> StoreResult<Vec<String>> {
    let machines = machines(c).await?;
    let root = machines.get(&token).copied().unwrap_or(token);
    let mut family: Vec<String> = machines
        .into_iter()
        .filter(|(_, m)| *m == root)
        .map(|(t, _)| t.to_string())
        .collect();
    family.sort();
    Ok(family)
}

/// Every token mapped to its machine (`machine_of`: the newest token of its chain).
async fn machines(
    c: &mut SqliteConnection,
) -> StoreResult<std::collections::HashMap<TokenId, TokenId>> {
    let rows = sqlx::query("SELECT id, replaced_by FROM tokens")
        .fetch_all(&mut *c)
        .await?;
    let mut replaced = std::collections::HashMap::new();
    let mut all = Vec::new();
    for row in &rows {
        let id: TokenId = uuid_of(row.try_get("id")?)?;
        let by: Option<String> = row.try_get("replaced_by")?;
        if let Some(by) = by {
            replaced.insert(id, uuid_of::<TokenId>(&by)?);
        }
        all.push(id);
    }
    Ok(all
        .into_iter()
        .map(|t| (t, machine_of(t, &replaced)))
        .collect())
}

/// The agent `(project, to, harness)` should fold into, creating it when there is none.
/// A row folded into `from` (renaming back to an earlier name) is revived; a row folded
/// elsewhere resolves to the agent it was folded into, unless `free_slot`: then that row,
/// another machine's retired agent, keeps its id, history and fold but moves out of the way
/// to a retired name (`retired_host`), and a new live agent named `to` is created
/// (`axl move --merge`: the destination a token's alias names must be a live agent of that
/// name, and the other machine's old id must keep resolving to its own survivor).
// The scope is one more argument than the Postgres twin, which reads it from the
// transaction.
#[allow(clippy::too_many_arguments)]
async fn rename_target(
    c: &mut SqliteConnection,
    in_scope: &str,
    from: &str,
    project: Option<&str>,
    to: &str,
    harness: &str,
    free_slot: bool,
    now: OffsetDateTime,
) -> StoreResult<String> {
    let row = sqlx::query(
        "SELECT id, merged_into FROM agents WHERE scope_id = ?1 AND project_id IS ?2
         AND host = ?3 AND harness = ?4",
    )
    .bind(in_scope)
    .bind(project)
    .bind(to)
    .bind(harness)
    .fetch_optional(&mut *c)
    .await?;
    let cursor = "INSERT INTO agent_cursors (scope_id, agent_id, project_id, acked_seq, updated_at)
                  VALUES (?1, ?2, ?3,
                          (SELECT COALESCE(MAX(seq), 0) FROM messages WHERE scope_id = ?1), ?4)
                  ON CONFLICT DO NOTHING";
    if let Some(row) = row {
        let id: String = row.try_get("id")?;
        let merged: Option<String> = row.try_get("merged_into")?;
        match merged {
            None => return Ok(id),
            Some(m) if m == from => {
                // Renaming back: the old row comes back to life (its folded id was `from`'s
                // survivor), starting after the newest message like a new agent.
                sqlx::query("UPDATE agents SET merged_into = NULL WHERE scope_id = ?1 AND id = ?2")
                    .bind(in_scope)
                    .bind(&id)
                    .execute(&mut *c)
                    .await?;
                if project.is_some() {
                    sqlx::query(cursor)
                        .bind(in_scope)
                        .bind(&id)
                        .bind(project)
                        .bind(ts::enc(now))
                        .execute(&mut *c)
                        .await?;
                }
                return Ok(id);
            }
            Some(_) if free_slot => {
                sqlx::query("UPDATE agents SET host = ?3 WHERE scope_id = ?1 AND id = ?2")
                    .bind(in_scope)
                    .bind(&id)
                    .bind(retired_host(to, &id))
                    .execute(&mut *c)
                    .await?;
            }
            Some(m) => return Ok(m),
        }
    }
    {
        let id = AgentId::new().to_string();
        sqlx::query(
            "INSERT INTO agents (scope_id, id, project_id, host, harness, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(in_scope)
        .bind(&id)
        .bind(project)
        .bind(to)
        .bind(harness)
        .bind(ts::enc(now))
        .execute(&mut *c)
        .await?;
        if project.is_some() {
            sqlx::query(cursor)
                .bind(in_scope)
                .bind(&id)
                .bind(project)
                .bind(ts::enc(now))
                .execute(&mut *c)
                .await?;
        }
        Ok(id)
    }
}

/// The name a retired agent moves to when its slot is freed (`rename_target` with
/// `free_slot`): `<host>~retired-<its full id>`, unique per row however often one slot is
/// retired (a shortened UUIDv7 would not be: its leading digits are only the time, shared by
/// ids made within about a minute), and never a name a machine can send or be given (`~` is
/// outside the host-name alphabet), so neither identity resolution nor the Machines page
/// offers it. The 64-character host limit is for names that are sent or chosen; a stored
/// retired name may be longer.
fn retired_host(host: &str, id: &str) -> String {
    format!("{host}~retired-{id}")
}

/// One agent of a machine being renamed (see [`rename_agent`]).
pub(super) struct RenameAgent<'a> {
    pub from: &'a str,
    pub project: Option<&'a str>,
    /// Its current host name.
    pub host: &'a str,
    pub harness: &'a str,
    /// The new host name.
    pub to: &'a str,
    /// The machine's tokens as a JSON array: whose sessions move when `shared`.
    pub tokens: &'a str,
    /// Another machine's live sessions also use this agent: only `tokens`' sessions move.
    pub shared: bool,
    /// After a fold, retarget host eligibility everywhere (`rename_host`: one new name for
    /// the machine in every project). `false` leaves it to the caller (`axl move --merge`
    /// settles it per task, once every move is done).
    pub retarget: bool,
    /// When another machine's fold retired the agent named `to`, move that row to a retired
    /// name and create a live one (see `rename_target`); `rename_host` follows the fold.
    pub free_slot: bool,
}

/// Which open tasks [`retarget_eligible_host`] retargets.
#[derive(Debug, Clone, Copy)]
pub(super) enum EligibleScope<'a> {
    /// Every project, once no live agent anywhere has the old name (a host rename).
    Everywhere,
    /// This one task, once no live agent that could claim it (of its project, or of a
    /// project it also runs in) has the old name.
    Task(&'a str),
}

/// Open tasks asking for host `host`, each with every project it runs in (its own first,
/// then those of `task_projects`).
pub(super) async fn tasks_asking_for(
    c: &mut SqliteConnection,
    in_scope: &str,
    host: &str,
) -> StoreResult<Vec<(String, Option<String>, Vec<String>)>> {
    let rows: Vec<(String, Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT t.id, t.eligible_harness, t.project_id, p.project_id
           FROM tasks t LEFT JOIN task_projects p ON p.scope_id = ?1 AND p.task_id = t.id
          WHERE t.scope_id = ?1 AND t.eligible_host = ?2 AND t.status NOT IN ('done', 'cancelled')
          ORDER BY t.id, p.project_id",
    )
    .bind(in_scope)
    .bind(host)
    .fetch_all(&mut *c)
    .await?;
    let mut out: Vec<(String, Option<String>, Vec<String>)> = Vec::new();
    for (task, harness, home, also) in rows {
        if out.last().is_none_or(|(t, _, _)| *t != task) {
            out.push((task.clone(), harness, vec![home]));
        }
        if let (Some(p), Some((_, _, projects))) = (also, out.last_mut())
            && !projects.contains(&p)
        {
            projects.push(p);
        }
    }
    Ok(out)
}

/// Moves one agent of a machine to host name `to`, as a host rename does: the agent
/// `(project, to, harness)` is found, revived or created; both agents' due mail becomes
/// receipts (see `merge_project`); then either only `tokens`' live state moves to it
/// (`shared`) or the agent folds into it (`fold_agent`) and open tasks that asked for the old
/// name ask for the new one (`retarget_eligible_host`); the moved tasks' workspaces follow.
/// Returns the agent it now is. Used by `rename_host` and by `axl move --merge`.
pub(super) async fn rename_agent(
    c: &mut SqliteConnection,
    in_scope: &str,
    a: RenameAgent<'_>,
    now: OffsetDateTime,
) -> StoreResult<String> {
    let target = rename_target(
        c,
        in_scope,
        a.from,
        a.project,
        a.to,
        a.harness,
        a.free_slot,
        now,
    )
    .await?;
    // Due mail becomes receipts while each agent is still a separate recipient (see
    // `merge_project`): the fold moves cursors and ownership.
    materialize_for(c, in_scope, Some(a.from)).await?;
    materialize_for(c, in_scope, Some(&target)).await?;
    if a.shared {
        // Only this machine's live state moves: the claims and delegations of its sessions,
        // then the sessions (`?4`: the machine's tokens).
        for sql in [
            // Before the tasks move: the reservations of the tasks that move.
            "UPDATE file_reservations SET agent_id = ?3
              WHERE scope_id = ?1 AND agent_id = ?2
                AND task_id IN (SELECT t.id FROM tasks t
                                 WHERE t.scope_id = ?1 AND t.owner_agent_id = ?2
                                   AND t.owner_session_id IN (SELECT id FROM sessions
                                          WHERE scope_id = ?1 AND agent_id = ?2
                                            AND token_id IN (SELECT value FROM json_each(?4))))",
            "UPDATE tasks SET owner_agent_id = ?3
              WHERE scope_id = ?1 AND owner_agent_id = ?2
                AND owner_session_id IN (SELECT id FROM sessions
                                          WHERE scope_id = ?1 AND agent_id = ?2
                                            AND token_id IN (SELECT value FROM json_each(?4)))",
            "UPDATE delegations SET agent_id = ?3
              WHERE scope_id = ?1 AND agent_id = ?2
                AND session_id IN (SELECT id FROM sessions
                                    WHERE scope_id = ?1 AND agent_id = ?2
                                      AND token_id IN (SELECT value FROM json_each(?4)))",
            "UPDATE session_handoffs SET agent_id = ?3
              WHERE scope_id = ?1 AND agent_id = ?2
                AND session_id IN (SELECT id FROM sessions
                                    WHERE scope_id = ?1 AND agent_id = ?2
                                      AND token_id IN (SELECT value FROM json_each(?4)))",
            "UPDATE sessions SET agent_id = ?3
              WHERE scope_id = ?1 AND agent_id = ?2
                AND token_id IN (SELECT value FROM json_each(?4))",
        ] {
            sqlx::query(sql)
                .bind(in_scope)
                .bind(a.from)
                .bind(&target)
                .bind(a.tokens)
                .execute(&mut *c)
                .await?;
        }
    } else {
        fold_agent(c, in_scope, a.from, &target, now).await?;
        if a.retarget {
            retarget_eligible_host(c, in_scope, a.host, a.to, EligibleScope::Everywhere).await?;
        }
    }
    // Where this machine's (now the target's) tasks are worked on.
    sqlx::query(
        "UPDATE task_workspaces SET host = ?3
          WHERE scope_id = ?1 AND host = ?2 AND task_id IN (SELECT id FROM tasks
            WHERE scope_id = ?1 AND owner_agent_id = ?4)",
    )
    .bind(in_scope)
    .bind(a.host)
    .bind(a.to)
    .bind(&target)
    .execute(&mut *c)
    .await?;
    Ok(target)
}

/// Once no live agent that could claim them has the name `from`, only the renamed machine
/// answers to it: open tasks in `scope` that asked for host `from` ask for `to`.
pub(super) async fn retarget_eligible_host(
    c: &mut SqliteConnection,
    in_scope: &str,
    from: &str,
    to: &str,
    scope: EligibleScope<'_>,
) -> StoreResult<()> {
    match scope {
        EligibleScope::Everywhere => {
            sqlx::query(
                "UPDATE tasks SET eligible_host = ?3
                  WHERE scope_id = ?1 AND eligible_host = ?2 AND status NOT IN ('done', 'cancelled')
                    AND NOT EXISTS (SELECT 1 FROM agents g
                                     WHERE g.scope_id = ?1 AND g.host = ?2
                                       AND g.merged_into IS NULL)",
            )
            .bind(in_scope)
            .bind(from)
            .bind(to)
            .execute(&mut *c)
            .await?;
        }
        EligibleScope::Task(task) => {
            // Only agents that could claim the task count (the claim's own eligibility rule):
            // of its project or a project it also runs in, and of its harness when it asks
            // for one.
            sqlx::query(
                "UPDATE tasks SET eligible_host = ?3
                  WHERE scope_id = ?1 AND eligible_host = ?2 AND status NOT IN ('done', 'cancelled')
                    AND id = ?4
                    AND NOT EXISTS (SELECT 1 FROM agents g
                                     WHERE g.scope_id = ?1 AND g.host = ?2 AND g.merged_into IS NULL
                                       AND (tasks.eligible_harness IS NULL
                                            OR g.harness = tasks.eligible_harness)
                                       AND (g.project_id = tasks.project_id
                                            OR g.project_id IN (SELECT p.project_id
                                                                  FROM task_projects p
                                                                 WHERE p.scope_id = ?1
                                                                   AND p.task_id = tasks.id)))",
            )
            .bind(in_scope)
            .bind(from)
            .bind(to)
            .bind(task)
            .execute(&mut *c)
            .await?;
        }
    }
    Ok(())
}

/// Folds agent `from` into `target` as a host rename does (the caller materialised both
/// agents' due mail first): the old id, and ids folded into it, resolve to `target`; live
/// state (sessions, delegations, reservations, task ownership and creation) moves; its
/// cursor goes; mail it sent is acked for `target`. History keeps the old id. Also used by
/// `axl move --merge` for an imported agent the target knows under another host name.
pub(super) async fn fold_agent(
    c: &mut SqliteConnection,
    in_scope: &str,
    from: &str,
    target: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let mut own: Vec<String> =
        sqlx::query_scalar("SELECT id FROM agents WHERE scope_id = ?1 AND merged_into = ?2")
            .bind(in_scope)
            .bind(from)
            .fetch_all(&mut *c)
            .await?;
    own.push(from.to_string());
    for sql in [
        // The old id (and ids folded into it) resolve to the new agent, so the old label
        // keeps working; history keeps the old id.
        "UPDATE agents SET merged_into = ?3
          WHERE scope_id = ?1 AND (id = ?2 OR merged_into = ?2) AND id <> ?3",
        "UPDATE sessions SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
        "UPDATE delegations SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
        "UPDATE session_handoffs SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
        "UPDATE file_reservations SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
        "UPDATE tasks SET owner_agent_id = ?3 WHERE scope_id = ?1 AND owner_agent_id = ?2",
        "UPDATE tasks SET created_by_agent_id = ?3
          WHERE scope_id = ?1 AND created_by_agent_id = ?2",
        "DELETE FROM agent_cursors WHERE scope_id = ?1 AND agent_id = ?2",
    ] {
        sqlx::query(sql)
            .bind(in_scope)
            .bind(from)
            .bind(target)
            .execute(&mut *c)
            .await?;
    }
    ack_own_mail(c, in_scope, target, &own, now).await
}

/// After a fold, the renamed agent's own mail (sent by `from`, or by agents folded into it
/// before) would show up as unread for `target`: a fold is normally of two different
/// agents, but a rename is one agent under a new name. Each such message gets an acked
/// receipt for `target`, so its inbox stays what it was.
async fn ack_own_mail(
    c: &mut SqliteConnection,
    in_scope: &str,
    target: &str,
    own: &[String],
    now: OffsetDateTime,
) -> StoreResult<()> {
    for sender in own {
        sqlx::query(concat!(
            "INSERT INTO message_recipients
                 (scope_id, message_id, recipient_agent_id, delivered_at, read_at, acked_at)
             SELECT m.scope_id, m.id, ?2, ?4, ?4, ?4 FROM messages m
              WHERE m.scope_id = ?1 AND m.from_agent_id = ?3 AND ",
            // Unbounded: an own post behind the watermark still needs its receipt, or it
            // comes back unread once the watermark resets (an archive import starts at 0).
            pending_messages!(unbounded),
            " ON CONFLICT DO NOTHING"
        ))
        .bind(in_scope)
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
        sqlx::query(concat!(
            "SELECT a.host AS host, s.token_id AS token_id,
                    MAX(s.last_heartbeat_at) AS last_seen, 0 AS renamed, NULL AS renamed_to
               FROM sessions s
               JOIN agents a ON a.scope_id = ?1 AND a.id = s.agent_id
               JOIN tokens t ON t.id = s.token_id
              WHERE s.scope_id = ?1 AND a.merged_into IS NULL AND t.revoked_at IS NULL
                AND t.kind = 'agent' AND s.last_heartbeat_at >= ?2
              GROUP BY a.host, s.token_id
             UNION ALL
             SELECT f.host AS host, s.token_id AS token_id,
                    MAX(s.last_heartbeat_at) AS last_seen, 1 AS renamed, a.host AS renamed_to
               FROM ",
            reservation!(),
            "
              GROUP BY f.host, s.token_id, a.host
             ORDER BY host, last_seen DESC, token_id"
        ))
        .bind(self.db.scope())
        .bind(ts::enc(since))
        .fetch_all(&mut *self.db.read().await?)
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
        let in_scope = self.db.scope();
        // One write transaction: SQLite's single write lock is taken up front, so no other
        // write lands between reading the sources and folding them.
        let mut tx = self.db.write().await?;
        let family = machine_family(&mut tx, token).await?;
        let fam = serde_json::to_string(&family).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        let sources = sqlx::query(RENAME_SOURCES)
            .bind(in_scope)
            .bind(&fam)
            .bind(to)
            .fetch_all(&mut *tx)
            .await?;
        let mut projects: Vec<(String, String)> = Vec::new();
        let mut out = HostRename::default();
        let mut old_hosts: Vec<String> = Vec::new();
        for row in sources {
            let from: String = row.try_get("id")?;
            let project: Option<String> = row.try_get("project_id")?;
            let host: String = row.try_get("host")?;
            old_hosts.push(host.clone());
            let harness: String = row.try_get("harness")?;
            let shared = row.try_get::<i64, _>("shared")? == 1;
            if let Some(p) = &project {
                projects.push((p.clone(), host.clone()));
            }
            let target = rename_agent(
                &mut tx,
                in_scope,
                RenameAgent {
                    from: &from,
                    project: project.as_deref(),
                    host: &host,
                    harness: &harness,
                    to,
                    tokens: &fam,
                    shared,
                    retarget: true,
                    free_slot: false,
                },
                now,
            )
            .await?;
            out.agents.push(RenamedAgent {
                from: uuid_of(&from)?,
                to: uuid_of(&target)?,
                shared,
            });
        }
        // Every local project of the machine's agents (folded or split): new sessions under
        // the new name find it through a folder alias (see `follow_local_project`).
        projects.sort();
        projects.dedup();
        for (project, _) in projects {
            out.local_projects +=
                follow_local_project(&mut tx, in_scope, &project, to, now).await?;
        }
        for t in &family {
            record_aliases(&mut tx, in_scope, t, &old_hosts, to, now).await?;
        }
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn release_host(
        &self,
        token: TokenId,
        host: &str,
        now: OffsetDateTime,
    ) -> StoreResult<HostRelease> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let family = machine_family(&mut tx, token).await?;
        let fam = serde_json::to_string(&family).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        // The rows that hold the name for another machine (see `reservation!`): the agent
        // they lead to has a session of a token outside this machine's family, even when it
        // has this machine's sessions too. Only the old name's row retires: that agent, its
        // sessions and the other machine's alias of the name stay, so the other machine keeps
        // its route. This machine's own renamed-away names stay, so renaming back revives them.
        let rows = sqlx::query(concat!(
            "SELECT f.id AS id, a.host AS to_host
               FROM agents f JOIN agents a ON a.scope_id = ?1 AND a.id = f.merged_into
              WHERE f.scope_id = ?1 AND f.id IN (SELECT f.id FROM ",
            reservation!(),
            "                 AND f.host = ?3 AND s.token_id NOT IN ",
            family!(),
            ")
              ORDER BY f.created_at, f.id"
        ))
        .bind(in_scope)
        .bind(&fam)
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        let mut out = HostRelease::default();
        let mut agents: Vec<String> = Vec::new();
        for row in rows {
            agents.push(row.try_get("id")?);
            let to: String = row.try_get("to_host")?;
            if !out.renamed_to.contains(&to) {
                out.renamed_to.push(to);
            }
        }
        out.renamed_to.sort();
        // Local projects found by (host, folder): another machine's must not catch this
        // machine's sessions in the same folder, so the folder aliases under the name and the
        // live local projects of the name retire too (ids, keys and history stay). First,
        // each gets a folder alias under the names it led to (an alias is copied; a project
        // follows, see `follow_local_project`), so the renamed machine's bridges, still
        // sending the old name, find the same project there (see `IdentityService::resolve`).
        let aliases: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT a.key, a.project_id, a.local_folder FROM project_aliases a
              WHERE a.scope_id = ?1 AND a.local_host = ?3 AND a.local_folder IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM sessions s JOIN agents g ON g.scope_id = ?1
                  AND g.id = s.agent_id
                                 WHERE s.scope_id = ?1 AND g.project_id = a.project_id
                                   AND s.token_id IN (SELECT value FROM json_each(?2)))
              ORDER BY a.created_at, a.id",
        )
        .bind(in_scope)
        .bind(&fam)
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        let projects: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.id, p.local_folder FROM projects p
              WHERE p.scope_id = ?1 AND p.local_host = ?3 AND p.local_folder IS NOT NULL
                AND p.merged_into IS NULL
                AND NOT EXISTS (SELECT 1 FROM sessions s JOIN agents g ON g.scope_id = ?1
                  AND g.id = s.agent_id
                                 WHERE s.scope_id = ?1 AND g.project_id = p.id
                                   AND s.token_id IN (SELECT value FROM json_each(?2)))
              ORDER BY p.created_at, p.id",
        )
        .bind(in_scope)
        .bind(&fam)
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        for (key, project, folder) in &aliases {
            for to in &out.renamed_to {
                sqlx::query(
                    "INSERT INTO project_aliases
                         (scope_id, id, key, project_id, local_host, local_folder, created_at)
                     SELECT ?2, ?3, ?4, ?5, ?6, ?7, ?8
                      WHERE NOT EXISTS (SELECT 1 FROM project_aliases x
                                         WHERE x.scope_id = ?1 AND x.local_host = ?6
                                           AND x.local_folder = ?7
                                           AND x.project_id = ?5)",
                )
                .bind(in_scope)
                .bind(self.db.scope())
                .bind(ProjectId::new().to_string())
                .bind(key)
                .bind(project)
                .bind(to)
                .bind(folder)
                .bind(ts::enc(now))
                .execute(&mut *tx)
                .await?;
            }
        }
        for (project, _) in &projects {
            for to in &out.renamed_to {
                follow_local_project(&mut tx, in_scope, project, to, now).await?;
            }
        }
        // Before anything retires: every live machine with a session in a project whose route
        // retires must still reach it under the name its rename alias leads to. Otherwise
        // (another project holds that folder there) the release is refused and rolled back.
        let routes = projects
            .iter()
            .map(|(p, f)| (p, f))
            .chain(aliases.iter().map(|(_, p, f)| (p, f)));
        // A machine is its whole token family: a session of one of its tokens, and the
        // alias of `host` under any of them (a re-login's tokens share one machine).
        let machine_of = machines(&mut tx).await?;
        let mut leads: std::collections::HashMap<TokenId, Vec<String>> = Default::default();
        let aliased: Vec<(String, String)> = sqlx::query_as(
            "SELECT token_id, to_host FROM host_aliases WHERE scope_id = ?1
             AND host = ?2 ORDER BY to_host",
        )
        .bind(in_scope)
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        for (t, to) in aliased {
            let t: TokenId = uuid_of(&t)?;
            let to_hosts = leads
                .entry(machine_of.get(&t).copied().unwrap_or(t))
                .or_default();
            if !to_hosts.contains(&to) {
                to_hosts.push(to);
            }
        }
        for (project, folder) in routes {
            let users: Vec<(String, String)> = sqlx::query_as(
                "SELECT DISTINCT t.id, t.label
                   FROM sessions s JOIN agents g ON g.scope_id = ?1 AND g.id = s.agent_id
                   JOIN tokens t ON t.id = s.token_id
                  WHERE s.scope_id = ?1 AND g.project_id = ?3 AND t.revoked_at IS NULL
                    AND t.id NOT IN (SELECT value FROM json_each(?2))
                  ORDER BY t.label, t.id",
            )
            .bind(in_scope)
            .bind(&fam)
            .bind(project)
            .fetch_all(&mut *tx)
            .await?;
            let mut machines: Vec<(String, String)> = Vec::new();
            for (t, label) in users {
                let t: TokenId = uuid_of(&t)?;
                let m = machine_of.get(&t).copied().unwrap_or(t);
                for to in leads.get(&m).into_iter().flatten() {
                    if !machines.contains(&(label.clone(), to.clone())) {
                        machines.push((label.clone(), to.clone()));
                    }
                }
            }
            for (machine, to) in machines {
                let reached: Option<String> =
                    sqlx::query_scalar(concat!("SELECT ", local_route!("?2", "?3")))
                        .bind(in_scope)
                        .bind(&to)
                        .bind(folder)
                        .fetch_one(&mut *tx)
                        .await?;
                if reached.as_deref() != Some(project.as_str()) {
                    let key: String = sqlx::query_scalar(
                        "SELECT key FROM projects WHERE scope_id = ?1 AND id = ?2",
                    )
                    .bind(in_scope)
                    .bind(project)
                    .fetch_one(&mut *tx)
                    .await?;
                    // Dropping the transaction rolls the aliases above back: nothing changed.
                    return Ok(HostRelease {
                        blocked: Some(ReleaseBlock {
                            machine,
                            project: key,
                            renamed_to: to,
                        }),
                        ..HostRelease::default()
                    });
                }
            }
        }
        for id in &agents {
            sqlx::query("UPDATE agents SET host = ?3 WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(id)
                .bind(retired_host(host, id))
                .execute(&mut *tx)
                .await?;
            out.agents.push(uuid_of(id)?);
        }
        sqlx::query(
            "UPDATE project_aliases SET local_host = local_host || '~retired-' || id
              WHERE scope_id = ?1 AND local_host = ?3
                AND NOT EXISTS (SELECT 1 FROM sessions s JOIN agents g ON g.scope_id = ?1
                  AND g.id = s.agent_id
                                 WHERE s.scope_id = ?1 AND g.project_id = project_aliases.project_id
                                   AND s.token_id IN (SELECT value FROM json_each(?2)))",
        )
        .bind(in_scope)
        .bind(&fam)
        .bind(host)
        .execute(&mut *tx)
        .await?;
        for (project, _) in &projects {
            sqlx::query("UPDATE projects SET local_host = ?3 WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(project)
                .bind(retired_host(host, project))
                .execute(&mut *tx)
                .await?;
            out.projects.push(uuid_of(project)?);
        }
        if !out.agents.is_empty() || !out.projects.is_empty() {
            sqlx::query(
                "INSERT INTO host_releases
                     (scope_id, id, host, token_id, renamed_to, agents, projects, released_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .bind(in_scope)
            .bind(uuid::Uuid::now_v7().to_string())
            .bind(host)
            .bind(token.to_string())
            .bind(out.renamed_to.join(","))
            .bind(out.agents.len() as i64)
            .bind(out.projects.len() as i64)
            .bind(ts::enc(now))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(out)
    }

    pub(super) async fn host_alias(
        &self,
        token: TokenId,
        host: &str,
    ) -> StoreResult<Option<String>> {
        let in_scope = self.db.scope();
        let mut c = self.db.read().await?;
        let exact: Option<String> = sqlx::query_scalar(
            "SELECT to_host FROM host_aliases WHERE scope_id = ?1 AND token_id = ?2 AND host = ?3",
        )
        .bind(in_scope)
        .bind(token.to_string())
        .bind(host)
        .fetch_optional(&mut *c)
        .await?;
        if exact.is_some() {
            return Ok(exact);
        }
        // Another token of the machine (a re-login before or after the rename) may hold the
        // alias. Newest row first; the family's newest token wins over its older ones.
        let rows = sqlx::query(
            "SELECT token_id, to_host FROM host_aliases WHERE scope_id = ?1 AND host = ?2
              ORDER BY created_at DESC, to_host DESC",
        )
        .bind(in_scope)
        .bind(host)
        .fetch_all(&mut *c)
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        // The machine is the token family (`machine_family`): every token mapped to its root.
        let machines = machines(&mut c).await?;
        let machine = |t: TokenId| machines.get(&t).copied().unwrap_or(t);
        let root = machine(token);
        let mut best: Option<String> = None;
        for row in rows {
            let t: TokenId = uuid_of(row.try_get("token_id")?)?;
            if machine(t) != root {
                continue;
            }
            let to: String = row.try_get("to_host")?;
            if t == root {
                return Ok(Some(to));
            }
            best.get_or_insert(to);
        }
        Ok(best)
    }

    pub(super) async fn replace_token(&self, old: TokenId, new_hash: &str) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE tokens SET replaced_by = (SELECT n.id FROM tokens n WHERE n.hash = ?2)
              WHERE id = ?1 AND replaced_by IS NULL
                AND EXISTS (SELECT 1 FROM tokens n WHERE n.hash = ?2 AND n.id <> ?1)",
        )
        .bind(old.to_string())
        .bind(new_hash)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// After a rename, every old name of machine `token` (these, and earlier ones) maps to `to`;
/// `to` itself is no alias (renaming back).
async fn record_aliases(
    c: &mut SqliteConnection,
    in_scope: &str,
    token: &str,
    old_hosts: &[String],
    to: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query("UPDATE host_aliases SET to_host = ?3 WHERE scope_id = ?1 AND token_id = ?2")
        .bind(in_scope)
        .bind(token)
        .bind(to)
        .execute(&mut *c)
        .await?;
    for host in old_hosts {
        sqlx::query(
            "INSERT INTO host_aliases (scope_id, token_id, host, to_host, created_at) VALUES (?1,
                                       ?2, ?3, ?4, ?5)
             ON CONFLICT (scope_id, token_id, host) DO UPDATE SET to_host = excluded.to_host",
        )
        .bind(in_scope)
        .bind(token)
        .bind(host)
        .bind(to)
        .bind(ts::enc(now))
        .execute(&mut *c)
        .await?;
    }
    sqlx::query("DELETE FROM host_aliases WHERE scope_id = ?1 AND token_id = ?2 AND host = ?3")
        .bind(in_scope)
        .bind(token)
        .bind(to)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// Makes local project `project` (an agent of the renamed machine works in it) findable for
/// new sessions under the new name `to`: a folder alias `(to, folder)`, unless it sits under
/// `to` already or something else does. Running bridges need nothing: they keep sending
/// their original host, and `IdentityService::resolve` finds projects with that host
/// (physically, or through any alias recorded under it). Returns 1 when an alias was added.
async fn follow_local_project(
    c: &mut SqliteConnection,
    in_scope: &str,
    project: &str,
    to: &str,
    now: OffsetDateTime,
) -> StoreResult<u32> {
    let added = sqlx::query(
        "INSERT INTO project_aliases
             (scope_id, id, key, project_id, local_host, local_folder, created_at)
         SELECT p.scope_id, ?4, key, id, ?3, local_folder, ?5 FROM projects p
          WHERE p.scope_id = ?1 AND p.id = ?2 AND p.merged_into IS NULL AND p.local_folder IS NOT
            NULL
            AND p.local_host <> ?3
            AND NOT EXISTS (SELECT 1 FROM projects q
                             WHERE q.scope_id = ?1 AND q.local_host = ?3
                               AND q.local_folder = p.local_folder)
            AND NOT EXISTS (SELECT 1 FROM project_aliases x
                             WHERE x.scope_id = ?1 AND x.project_id = p.id AND x.local_host = ?3
                               AND x.local_folder = p.local_folder)",
    )
    .bind(in_scope)
    .bind(project)
    .bind(to)
    .bind(ProjectId::new().to_string())
    .bind(ts::enc(now))
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok(added as u32)
}
