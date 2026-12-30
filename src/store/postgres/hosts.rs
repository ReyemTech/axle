//! Machine names: which token reports which host, and `rename_host`.

use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{AgentId, ProjectId, TokenId};
use crate::store::{
    HostRelease, HostRename, HostUse, ReleaseBlock, RenamedAgent, StoreResult, machine_of,
};

use super::PostgresStore;
use super::common::{MERGE_LOCK, materialize_for, scope_lock, task_lock};

/// The project `local_project` finds for (host `$h`, folder `$f`), as an SQL expression: the
/// live local project, else the newest folder alias to a still-local project, else the newest
/// folder alias of any kind (an adoption's). As `Store::local_route_is_mine`.
macro_rules! local_route {
    ($h:literal, $f:literal) => {
        concat!(
            "COALESCE(
                (SELECT p.id FROM projects p
                  WHERE p.local_host = ",
            $h,
            " AND p.local_folder = ",
            $f,
            "
                    AND p.merged_into IS NULL),
                (SELECT x.project_id FROM project_aliases x
                   JOIN projects p ON p.id = x.project_id
                  WHERE x.local_host = ",
            $h,
            " AND x.local_folder = ",
            $f,
            "
                    AND p.merged_into IS NULL AND p.local_folder IS NOT NULL
                  ORDER BY x.created_at DESC, x.id DESC LIMIT 1),
                (SELECT x.project_id FROM project_aliases x
                  WHERE x.local_host = ",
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
macro_rules! reservation {
    () => {
        "agents f
           JOIN agents a ON a.id = f.merged_into
           JOIN sessions s ON s.agent_id = a.id
          WHERE f.host <> a.host"
    };
}

/// As SQLite's `RENAME_SOURCES`, with the machine's tokens as `$1` (a uuid array).
const RENAME_SOURCES: &str = "
    SELECT a.id, a.project_id, a.host, a.harness,
           EXISTS (SELECT 1 FROM sessions o JOIN tokens t ON t.id = o.token_id
                    WHERE o.agent_id = a.id AND t.revoked_at IS NULL
                      AND NOT (o.token_id = ANY($1))
                      AND o.last_heartbeat_at >= (SELECT MIN(m.started_at) FROM sessions m
                                                   WHERE m.agent_id = a.id
                                                     AND m.token_id = ANY($1))) AS shared
      FROM agents a
     WHERE a.merged_into IS NULL AND a.host <> $2
       AND EXISTS (SELECT 1 FROM sessions s WHERE s.agent_id = a.id AND s.token_id = ANY($1))
     ORDER BY a.created_at, a.id
     FOR UPDATE OF a";

/// As SQLite's `machine_family`.
pub(super) async fn machine_family(c: &mut PgConnection, token: TokenId) -> StoreResult<Vec<Uuid>> {
    let machines = machines(c).await?;
    let root = machines.get(&token).copied().unwrap_or(token);
    let mut family: Vec<Uuid> = machines
        .into_iter()
        .filter(|(_, m)| *m == root)
        .map(|(t, _)| t.as_uuid())
        .collect();
    family.sort();
    Ok(family)
}

/// As SQLite's `machines`.
async fn machines(
    c: &mut PgConnection,
) -> StoreResult<std::collections::HashMap<TokenId, TokenId>> {
    let rows = sqlx::query("SELECT id, replaced_by FROM tokens")
        .fetch_all(&mut *c)
        .await?;
    let mut replaced = std::collections::HashMap::new();
    let mut all = Vec::new();
    for row in &rows {
        let id: TokenId = row.try_get::<Uuid, _>("id")?.into();
        if let Some(by) = row.try_get::<Option<Uuid>, _>("replaced_by")? {
            replaced.insert(id, TokenId::from(by));
        }
        all.push(id);
    }
    Ok(all
        .into_iter()
        .map(|t| (t, machine_of(t, &replaced)))
        .collect())
}

const CURSOR: &str = "INSERT INTO agent_cursors (agent_id, project_id, acked_seq, updated_at)
                      VALUES ($1, $2, (SELECT COALESCE(MAX(seq), 0) FROM messages), $3)
                      ON CONFLICT DO NOTHING";

/// As SQLite's `rename_target`.
async fn rename_target(
    c: &mut PgConnection,
    from: Uuid,
    project: Option<Uuid>,
    to: &str,
    harness: &str,
    free_slot: bool,
    now: OffsetDateTime,
) -> StoreResult<Uuid> {
    let row = sqlx::query(
        "SELECT id, merged_into FROM agents
          WHERE project_id IS NOT DISTINCT FROM $1 AND host = $2 AND harness = $3
          FOR UPDATE",
    )
    .bind(project)
    .bind(to)
    .bind(harness)
    .fetch_optional(&mut *c)
    .await?;
    if let Some(row) = row {
        let id: Uuid = row.try_get("id")?;
        let merged: Option<Uuid> = row.try_get("merged_into")?;
        match merged {
            None => return Ok(id),
            Some(m) if m == from => {
                sqlx::query("UPDATE agents SET merged_into = NULL WHERE id = $1")
                    .bind(id)
                    .execute(&mut *c)
                    .await?;
                if project.is_some() {
                    sqlx::query(CURSOR)
                        .bind(id)
                        .bind(project)
                        .bind(now)
                        .execute(&mut *c)
                        .await?;
                }
                return Ok(id);
            }
            Some(_) if free_slot => {
                sqlx::query("UPDATE agents SET host = $2 WHERE id = $1")
                    .bind(id)
                    .bind(retired_host(to, &id.to_string()))
                    .execute(&mut *c)
                    .await?;
            }
            Some(m) => return Ok(m),
        }
    }
    {
        let id = AgentId::new().as_uuid();
        sqlx::query(
            "INSERT INTO agents (id, project_id, host, harness, created_at)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id)
        .bind(project)
        .bind(to)
        .bind(harness)
        .bind(now)
        .execute(&mut *c)
        .await?;
        if project.is_some() {
            sqlx::query(CURSOR)
                .bind(id)
                .bind(project)
                .bind(now)
                .execute(&mut *c)
                .await?;
        }
        Ok(id)
    }
}

/// As SQLite's `retired_host`.
fn retired_host(host: &str, id: &str) -> String {
    format!("{host}~retired-{id}")
}

/// As SQLite's `follow_local_project`.
async fn follow_local_project(
    c: &mut PgConnection,
    project: Uuid,
    to: &str,
    now: OffsetDateTime,
) -> StoreResult<u32> {
    let added = sqlx::query(
        "INSERT INTO project_aliases (id, key, project_id, local_host, local_folder, created_at)
         SELECT $3, key, id, $2, local_folder, $4 FROM projects p
          WHERE p.id = $1 AND p.merged_into IS NULL AND p.local_folder IS NOT NULL
            AND p.local_host <> $2
            AND NOT EXISTS (SELECT 1 FROM projects q
                             WHERE q.local_host = $2 AND q.local_folder = p.local_folder)
            AND NOT EXISTS (SELECT 1 FROM project_aliases x
                             WHERE x.project_id = p.id AND x.local_host = $2
                               AND x.local_folder = p.local_folder)",
    )
    .bind(project)
    .bind(to)
    .bind(ProjectId::new().as_uuid())
    .bind(now)
    .execute(&mut *c)
    .await?
    .rows_affected();
    Ok(added as u32)
}

/// One agent of a machine being renamed (see [`rename_agent`]).
pub(super) struct RenameAgent<'a> {
    pub from: Uuid,
    pub project: Option<Uuid>,
    /// Its current host name.
    pub host: &'a str,
    pub harness: &'a str,
    /// The new host name.
    pub to: &'a str,
    /// The machine's tokens: whose sessions move when `shared`.
    pub tokens: &'a [Uuid],
    /// Another machine's live sessions also use this agent: only `tokens`' sessions move.
    pub shared: bool,
    /// After a fold, retarget host eligibility everywhere (`rename_host`). `false` leaves it
    /// to the caller (`axl move --merge` settles it per task).
    pub retarget: bool,
    /// When another machine's fold retired the agent named `to`, move that row to a retired
    /// name and create a live one (see `rename_target`); `rename_host` follows the fold.
    pub free_slot: bool,
}

/// Which open tasks [`retarget_eligible_host`] retargets (as SQLite's).
#[derive(Debug, Clone, Copy)]
pub(super) enum EligibleScope {
    Everywhere,
    Task(Uuid),
}

/// As SQLite's `tasks_asking_for`.
pub(super) async fn tasks_asking_for(
    c: &mut PgConnection,
    host: &str,
) -> StoreResult<Vec<(Uuid, Option<String>, Vec<Uuid>)>> {
    let rows: Vec<(Uuid, Option<String>, Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT t.id, t.eligible_harness, t.project_id, p.project_id
           FROM tasks t LEFT JOIN task_projects p ON p.task_id = t.id
          WHERE t.eligible_host = $1 AND t.status NOT IN ('done', 'cancelled')
          ORDER BY t.id, p.project_id",
    )
    .bind(host)
    .fetch_all(&mut *c)
    .await?;
    let mut out: Vec<(Uuid, Option<String>, Vec<Uuid>)> = Vec::new();
    for (task, harness, home, also) in rows {
        if out.last().is_none_or(|(t, _, _)| *t != task) {
            out.push((task, harness, vec![home]));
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
    c: &mut PgConnection,
    a: RenameAgent<'_>,
    now: OffsetDateTime,
) -> StoreResult<Uuid> {
    let target = rename_target(c, a.from, a.project, a.to, a.harness, a.free_slot, now).await?;
    materialize_for(c, Some(a.from)).await?;
    materialize_for(c, Some(target)).await?;
    if a.shared {
        for sql in [
            // Before the tasks move: the reservations of the tasks that move.
            "UPDATE file_reservations SET agent_id = $2
              WHERE agent_id = $1
                AND task_id IN (SELECT t.id FROM tasks t
                                 WHERE t.owner_agent_id = $1
                                   AND t.owner_session_id IN (SELECT id FROM sessions
                                          WHERE agent_id = $1 AND token_id = ANY($3)))",
            "UPDATE tasks SET owner_agent_id = $2
              WHERE owner_agent_id = $1
                AND owner_session_id IN (SELECT id FROM sessions
                                          WHERE agent_id = $1 AND token_id = ANY($3))",
            "UPDATE delegations SET agent_id = $2
              WHERE agent_id = $1
                AND session_id IN (SELECT id FROM sessions
                                    WHERE agent_id = $1 AND token_id = ANY($3))",
            "UPDATE session_handoffs SET agent_id = $2
              WHERE agent_id = $1
                AND session_id IN (SELECT id FROM sessions
                                    WHERE agent_id = $1 AND token_id = ANY($3))",
            "UPDATE sessions SET agent_id = $2 WHERE agent_id = $1 AND token_id = ANY($3)",
        ] {
            sqlx::query(sql)
                .bind(a.from)
                .bind(target)
                .bind(a.tokens)
                .execute(&mut *c)
                .await?;
        }
    } else {
        fold_agent(c, a.from, target, now).await?;
        if a.retarget {
            retarget_eligible_host(c, a.host, a.to, EligibleScope::Everywhere).await?;
        }
    }
    sqlx::query(
        "UPDATE task_workspaces SET host = $2
          WHERE host = $1 AND task_id IN (SELECT id FROM tasks WHERE owner_agent_id = $3)",
    )
    .bind(a.host)
    .bind(a.to)
    .bind(target)
    .execute(&mut *c)
    .await?;
    Ok(target)
}

/// Once no live agent has the name `from`, only the renamed machine answers to it: open
/// tasks that asked for host `from` ask for `to`.
pub(super) async fn retarget_eligible_host(
    c: &mut PgConnection,
    from: &str,
    to: &str,
    scope: EligibleScope,
) -> StoreResult<()> {
    match scope {
        EligibleScope::Everywhere => {
            sqlx::query(
                "UPDATE tasks SET eligible_host = $2
                  WHERE eligible_host = $1 AND status NOT IN ('done', 'cancelled')
                    AND NOT EXISTS (SELECT 1 FROM agents g
                                     WHERE g.host = $1 AND g.merged_into IS NULL)",
            )
            .bind(from)
            .bind(to)
            .execute(&mut *c)
            .await?;
        }
        EligibleScope::Task(task) => {
            sqlx::query(
                "UPDATE tasks SET eligible_host = $2
                  WHERE eligible_host = $1 AND status NOT IN ('done', 'cancelled')
                    AND id = $3
                    AND NOT EXISTS (SELECT 1 FROM agents g
                                     WHERE g.host = $1 AND g.merged_into IS NULL
                                       AND (tasks.eligible_harness IS NULL
                                            OR g.harness = tasks.eligible_harness)
                                       AND (g.project_id = tasks.project_id
                                            OR g.project_id IN (SELECT p.project_id
                                                                  FROM task_projects p
                                                                 WHERE p.task_id = tasks.id)))",
            )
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
/// Locks agent rows before task rows, the reverse of a claim's requirement check
/// (`requirements_met`); every caller must hold `MERGE_LOCK` exclusively so they never meet.
pub(super) async fn fold_agent(
    c: &mut PgConnection,
    from: Uuid,
    target: Uuid,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let mut own: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE merged_into = $1")
        .bind(from)
        .fetch_all(&mut *c)
        .await?;
    own.push(from);
    for sql in [
        "UPDATE agents SET merged_into = $2
          WHERE (id = $1 OR merged_into = $1) AND id <> $2",
        "UPDATE sessions SET agent_id = $2 WHERE agent_id = $1",
        "UPDATE delegations SET agent_id = $2 WHERE agent_id = $1",
        "UPDATE session_handoffs SET agent_id = $2 WHERE agent_id = $1",
        "UPDATE file_reservations SET agent_id = $2 WHERE agent_id = $1",
        "UPDATE tasks SET owner_agent_id = $2 WHERE owner_agent_id = $1",
        "UPDATE tasks SET created_by_agent_id = $2 WHERE created_by_agent_id = $1",
    ] {
        sqlx::query(sql)
            .bind(from)
            .bind(target)
            .execute(&mut *c)
            .await?;
    }
    sqlx::query("DELETE FROM agent_cursors WHERE agent_id = $1")
        .bind(from)
        .execute(&mut *c)
        .await?;
    ack_own_mail(c, target, &own, now).await
}

/// As SQLite's `ack_own_mail`.
async fn ack_own_mail(
    c: &mut PgConnection,
    target: Uuid,
    own: &[Uuid],
    now: OffsetDateTime,
) -> StoreResult<()> {
    for sender in own {
        sqlx::query(concat!(
            "INSERT INTO message_recipients
                 (message_id, recipient_agent_id, delivered_at, read_at, acked_at)
             SELECT m.id, $1::uuid, $3, $3, $3 FROM ",
            pending_messages!("$4"),
            " AND m.from_agent_id = $2 ON CONFLICT ON CONSTRAINT message_recipients_unique DO NOTHING"
        ))
        .bind(target)
        .bind(sender)
        .bind(now)
        // Watermark 0: an own post behind the watermark still needs its receipt, or it
        // comes back unread once the watermark resets (an archive import starts at 0).
        .bind(0i64)
        .execute(&mut *c)
        .await?;
    }
    Ok(())
}

impl PostgresStore {
    pub(super) async fn host_uses(&self, since: OffsetDateTime) -> StoreResult<Vec<HostUse>> {
        sqlx::query(concat!(
            "SELECT a.host AS host, s.token_id AS token_id,
                    MAX(s.last_heartbeat_at) AS last_seen, FALSE AS renamed,
                    NULL::text AS renamed_to
               FROM sessions s
               JOIN agents a ON a.id = s.agent_id
               JOIN tokens t ON t.id = s.token_id
              WHERE a.merged_into IS NULL AND t.revoked_at IS NULL
                AND t.kind = 'agent' AND s.last_heartbeat_at >= $1
              GROUP BY a.host, s.token_id
             UNION ALL
             SELECT f.host AS host, s.token_id AS token_id,
                    MAX(s.last_heartbeat_at) AS last_seen, TRUE AS renamed,
                    a.host AS renamed_to
               FROM ",
            reservation!(),
            "
              GROUP BY f.host, s.token_id, a.host
             ORDER BY host, last_seen DESC, token_id"
        ))
        .bind(since)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(HostUse {
                host: row.try_get("host")?,
                token: row.try_get::<Uuid, _>("token_id")?.into(),
                last_seen: row.try_get("last_seen")?,
                renamed_from: row.try_get("renamed")?,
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
        // The lock order: `MERGE_LOCK` exclusive (a rename folds agents, like an adoption
        // folds projects, so no write may resolve an agent id while it runs), then
        // `TASK_LOCK` (it moves many task rows), then rows.
        let mut tx = self.db.write().await?;
        scope_lock(&mut tx, MERGE_LOCK).await?;
        task_lock(&mut tx).await?;
        let family = machine_family(&mut tx, token).await?;
        let sources = sqlx::query(RENAME_SOURCES)
            .bind(&family)
            .bind(to)
            .fetch_all(&mut *tx)
            .await?;
        let mut projects: Vec<(Uuid, String)> = Vec::new();
        let mut out = HostRename::default();
        let mut old_hosts: Vec<String> = Vec::new();
        for row in sources {
            let from: Uuid = row.try_get("id")?;
            let project: Option<Uuid> = row.try_get("project_id")?;
            let host: String = row.try_get("host")?;
            old_hosts.push(host.clone());
            let harness: String = row.try_get("harness")?;
            let shared: bool = row.try_get("shared")?;
            if let Some(p) = project {
                projects.push((p, host.clone()));
            }
            let target = rename_agent(
                &mut tx,
                RenameAgent {
                    from,
                    project,
                    host: &host,
                    harness: &harness,
                    to,
                    tokens: &family,
                    shared,
                    retarget: true,
                    free_slot: false,
                },
                now,
            )
            .await?;
            out.agents.push(RenamedAgent {
                from: from.into(),
                to: target.into(),
                shared,
            });
        }
        // As SQLite's: every local project of the machine's agents follows the new name.
        projects.sort();
        projects.dedup();
        for (project, _) in projects {
            out.local_projects += follow_local_project(&mut tx, project, to, now).await?;
        }
        for t in &family {
            record_aliases(&mut tx, *t, &old_hosts, to, now).await?;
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
        // As `rename_host`: agent rows change name, so no write may resolve one meanwhile.
        let mut tx = self.db.write().await?;
        scope_lock(&mut tx, MERGE_LOCK).await?;
        let family = machine_family(&mut tx, token).await?;
        let fam = &family;
        // As SQLite's: the rows that hold the name for another machine (see `reservation!`).
        let rows = sqlx::query(concat!(
            "SELECT f.id AS id, a.host AS to_host
               FROM agents f JOIN agents a ON a.id = f.merged_into
              WHERE f.id IN (SELECT f.id FROM ",
            reservation!(),
            "                 AND f.host = $2 AND NOT (s.token_id = ANY($1)))
              ORDER BY f.created_at, f.id
              FOR UPDATE OF f"
        ))
        .bind(fam)
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        let mut out = HostRelease::default();
        let mut agents: Vec<Uuid> = Vec::new();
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
        let aliases: Vec<(String, Uuid, String)> = sqlx::query_as(
            "SELECT a.key, a.project_id, a.local_folder FROM project_aliases a
              WHERE a.local_host = $2 AND a.local_folder IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM sessions s JOIN agents g ON g.id = s.agent_id
                                 WHERE g.project_id = a.project_id
                                   AND s.token_id = ANY($1))
              ORDER BY a.created_at, a.id",
        )
        .bind(fam)
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        let projects: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT p.id, p.local_folder FROM projects p
              WHERE p.local_host = $2 AND p.local_folder IS NOT NULL AND p.merged_into IS NULL
                AND NOT EXISTS (SELECT 1 FROM sessions s JOIN agents g ON g.id = s.agent_id
                                 WHERE g.project_id = p.id AND s.token_id = ANY($1))
              ORDER BY p.created_at, p.id
              FOR UPDATE OF p",
        )
        .bind(fam)
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        for (key, project, folder) in &aliases {
            for to in &out.renamed_to {
                sqlx::query(
                    "INSERT INTO project_aliases
                         (id, key, project_id, local_host, local_folder, created_at)
                     SELECT $1, $2, $3, $4, $5, $6
                      WHERE NOT EXISTS (SELECT 1 FROM project_aliases x
                                         WHERE x.local_host = $4 AND x.local_folder = $5
                                           AND x.project_id = $3)",
                )
                .bind(ProjectId::new().as_uuid())
                .bind(key)
                .bind(project)
                .bind(to)
                .bind(folder)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
        }
        for (project, _) in &projects {
            for to in &out.renamed_to {
                follow_local_project(&mut tx, *project, to, now).await?;
            }
        }
        // Before anything retires: every live machine with a session in a project whose route
        // retires must still reach it under the name its rename alias leads to. Otherwise
        // (another project holds that folder there) the release is refused and rolled back.
        let routes = projects
            .iter()
            .map(|(p, f)| (p, f))
            .chain(aliases.iter().map(|(_, p, f)| (p, f)));
        // As SQLite's: a machine is its whole token family.
        let machine_of = machines(&mut tx).await?;
        let mut leads: std::collections::HashMap<TokenId, Vec<String>> = Default::default();
        let aliased: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT token_id, to_host FROM host_aliases WHERE host = $1 ORDER BY to_host",
        )
        .bind(host)
        .fetch_all(&mut *tx)
        .await?;
        for (t, to) in aliased {
            let t = TokenId::from(t);
            let to_hosts = leads
                .entry(machine_of.get(&t).copied().unwrap_or(t))
                .or_default();
            if !to_hosts.contains(&to) {
                to_hosts.push(to);
            }
        }
        for (project, folder) in routes {
            let users: Vec<(Uuid, String)> = sqlx::query_as(
                "SELECT DISTINCT t.id, t.label
                   FROM sessions s JOIN agents g ON g.id = s.agent_id
                   JOIN tokens t ON t.id = s.token_id
                  WHERE g.project_id = $2 AND t.revoked_at IS NULL
                    AND NOT (t.id = ANY($1))
                  ORDER BY t.label, t.id",
            )
            .bind(fam)
            .bind(project)
            .fetch_all(&mut *tx)
            .await?;
            let mut machines: Vec<(String, String)> = Vec::new();
            for (t, label) in users {
                let t = TokenId::from(t);
                let m = machine_of.get(&t).copied().unwrap_or(t);
                for to in leads.get(&m).into_iter().flatten() {
                    if !machines.contains(&(label.clone(), to.clone())) {
                        machines.push((label.clone(), to.clone()));
                    }
                }
            }
            for (machine, to) in machines {
                let reached: Option<Uuid> =
                    sqlx::query_scalar(concat!("SELECT ", local_route!("$1", "$2")))
                        .bind(&to)
                        .bind(folder)
                        .fetch_one(&mut *tx)
                        .await?;
                if reached != Some(*project) {
                    let key: String = sqlx::query_scalar("SELECT key FROM projects WHERE id = $1")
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
            sqlx::query("UPDATE agents SET host = $2 WHERE id = $1")
                .bind(id)
                .bind(retired_host(host, &id.to_string()))
                .execute(&mut *tx)
                .await?;
            out.agents.push((*id).into());
        }
        sqlx::query(
            "UPDATE project_aliases SET local_host = local_host || '~retired-' || id::text
              WHERE local_host = $2
                AND NOT EXISTS (SELECT 1 FROM sessions s JOIN agents g ON g.id = s.agent_id
                                 WHERE g.project_id = project_aliases.project_id
                                   AND s.token_id = ANY($1))",
        )
        .bind(fam)
        .bind(host)
        .execute(&mut *tx)
        .await?;
        for (project, _) in &projects {
            sqlx::query("UPDATE projects SET local_host = $2 WHERE id = $1")
                .bind(project)
                .bind(retired_host(host, &project.to_string()))
                .execute(&mut *tx)
                .await?;
            out.projects.push((*project).into());
        }
        if !out.agents.is_empty() || !out.projects.is_empty() {
            sqlx::query(
                "INSERT INTO host_releases
                     (id, host, token_id, renamed_to, agents, projects, released_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(Uuid::now_v7())
            .bind(host)
            .bind(token.as_uuid())
            .bind(out.renamed_to.join(","))
            .bind(out.agents.len() as i64)
            .bind(out.projects.len() as i64)
            .bind(now)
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
        let mut c = self.db.read().await?;
        let exact: Option<String> = sqlx::query_scalar(
            "SELECT to_host FROM host_aliases WHERE token_id = $1 AND host = $2",
        )
        .bind(token.as_uuid())
        .bind(host)
        .fetch_optional(&mut *c)
        .await?;
        if exact.is_some() {
            return Ok(exact);
        }
        // As SQLite's: any token of the machine, the newest token's row first.
        let rows = sqlx::query(
            "SELECT token_id, to_host FROM host_aliases WHERE host = $1
              ORDER BY created_at DESC, to_host DESC",
        )
        .bind(host)
        .fetch_all(&mut *c)
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let machines = machines(&mut c).await?;
        let machine = |t: TokenId| machines.get(&t).copied().unwrap_or(t);
        let root = machine(token);
        let mut best: Option<String> = None;
        for row in rows {
            let t: TokenId = row.try_get::<Uuid, _>("token_id")?.into();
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
            "UPDATE tokens SET replaced_by = (SELECT n.id FROM tokens n WHERE n.hash = $2)
              WHERE id = $1 AND replaced_by IS NULL
                AND EXISTS (SELECT 1 FROM tokens n WHERE n.hash = $2 AND n.id <> $1)",
        )
        .bind(old.as_uuid())
        .bind(new_hash)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// As SQLite's `record_aliases`.
async fn record_aliases(
    c: &mut PgConnection,
    token: Uuid,
    old_hosts: &[String],
    to: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query("UPDATE host_aliases SET to_host = $2 WHERE token_id = $1")
        .bind(token)
        .bind(to)
        .execute(&mut *c)
        .await?;
    for host in old_hosts {
        sqlx::query(
            "INSERT INTO host_aliases (token_id, host, to_host, created_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (scope_id, token_id, host) DO UPDATE SET to_host = excluded.to_host",
        )
        .bind(token)
        .bind(host)
        .bind(to)
        .bind(now)
        .execute(&mut *c)
        .await?;
    }
    sqlx::query("DELETE FROM host_aliases WHERE token_id = $1 AND host = $2")
        .bind(token)
        .bind(to)
        .execute(&mut *c)
        .await?;
    Ok(())
}
