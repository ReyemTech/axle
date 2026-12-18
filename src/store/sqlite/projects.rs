//! Projects: first contact, local projects, adoption and the fold of one project into another.

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::OffsetDateTime;

use crate::domain::{Adoption, Project, ProjectDelivery, ProjectId, ProjectSource, TokenId};
use crate::store::{
    FORGE_SYNC_CHUNK, ForgeRepoSeen, ForgeRepoSync, ForgeRepoSyncOutcome, ProjectActivity,
    ProjectForgeLink, StoreError, StoreResult, is_local_key,
};

use super::SqliteStore;
use super::common::{delivery_from, materialize_for, opt_ts, ts, upsert_delivery, uuid_of};

fn project_from(row: &SqliteRow) -> StoreResult<Project> {
    Ok(Project {
        id: uuid_of(row.try_get("id")?)?,
        key: row.try_get("key")?,
        display_name: row.try_get("display_name")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        source: ProjectSource::of(
            row.try_get("app_account")?,
            row.try_get::<Option<&str>, _>("local_host")?,
        ),
        local_host: row.try_get("local_host")?,
        adopt_key: row.try_get("adopt_key")?,
        hidden_at: opt_ts(row, "hidden_at")?,
        app_visible: row
            .try_get::<Option<i64>, _>("app_visible")?
            .map(|v| v != 0),
    })
}

/// The columns `project_from` reads (a macro so queries can `concat!` it statically), from
/// `FROM projects` (unaliased) in a statement that binds the scope as `?1`. The App account and visibility are aggregates over the
/// project's forge links (indexed by `(scope_id, project_id)`), in the same statement: the
/// account of its most recently seen visible link, and whether any link is visible.
macro_rules! project_cols {
    () => {
        "id, key, display_name, created_at, local_host, adopt_key, hidden_at,
         (SELECT COALESCE(a.account_login, f.account_external_id)
            FROM project_forge_repos f
            LEFT JOIN forge_accounts a
              ON a.scope_id = ?1 AND a.forge = f.forge AND a.host = f.host
             AND a.external_id = f.account_external_id
           WHERE f.scope_id = ?1 AND f.project_id = projects.id
           ORDER BY f.visible DESC, f.last_seen_at DESC, f.repo_id LIMIT 1) AS app_account,
         (SELECT MAX(f.visible) FROM project_forge_repos f
           WHERE f.scope_id = ?1 AND f.project_id = projects.id) AS app_visible"
    };
}

/// Where one listed repository's link points: the live project of its key, else the project
/// an alias of the key names, else the project its existing link names (a repository renamed
/// on the forge keeps its project, and `sync_forge_repo` records the new key as its alias).
/// The link is matched by repository id under any account of the forge host, most recently
/// seen first, so a repository transferred between two installed accounts keeps its project
/// too; the new account gets its own link, and the old account's link goes on that
/// account's next complete run. Merged projects resolve to their survivor.
async fn resolve_forge_project(
    c: &mut SqliteConnection,
    in_scope: &str,
    sync: &ForgeRepoSync<'_>,
    repo: &ForgeRepoSeen,
) -> StoreResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(p.merged_into, p.id) FROM projects p
          WHERE p.scope_id = ?1 AND p.id = COALESCE(
              (SELECT id FROM projects WHERE scope_id = ?1 AND key = ?2 AND merged_into IS NULL),
              (SELECT project_id FROM project_aliases WHERE scope_id = ?1 AND key = ?2
                ORDER BY created_at DESC, id DESC LIMIT 1),
              (SELECT project_id FROM project_forge_repos
                WHERE scope_id = ?1 AND forge = ?3 AND host = ?4 AND repo_id = ?5
                ORDER BY last_seen_at DESC, account_external_id LIMIT 1))",
    )
    .bind(in_scope)
    .bind(&repo.key)
    .bind(sync.forge)
    .bind(sync.host)
    .bind(repo.repo_id)
    .fetch_optional(&mut *c)
    .await?)
}

/// One listed repository: resolve or create its project, then upsert its link.
async fn sync_forge_repo(
    c: &mut SqliteConnection,
    in_scope: &str,
    sync: &ForgeRepoSync<'_>,
    repo: &ForgeRepoSeen,
    out: &mut ForgeRepoSyncOutcome,
) -> StoreResult<()> {
    let now = ts::enc(sync.now);
    let mut created = false;
    let project = match resolve_forge_project(c, in_scope, sync, repo).await? {
        Some(id) => id,
        None => {
            // The write transaction holds the database lock, so nothing raced the lookup;
            // a retired project holding the key (merged, no alias) resolves to its survivor.
            let inserted = sqlx::query(
                "INSERT INTO projects (scope_id, id, key, display_name, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (scope_id, key) DO NOTHING",
            )
            .bind(in_scope)
            .bind(ProjectId::new().to_string())
            .bind(&repo.key)
            .bind(&repo.display_name)
            .bind(&now)
            .execute(&mut *c)
            .await?;
            created = inserted.rows_affected() == 1;
            sqlx::query_scalar(
                "SELECT COALESCE(merged_into, id) FROM projects WHERE scope_id = ?1 AND key = ?2",
            )
            .bind(in_scope)
            .bind(&repo.key)
            .fetch_one(&mut *c)
            .await?
        }
    };
    let was: Option<(i64, bool)> = sqlx::query_as(
        "SELECT visible, archived_upstream FROM project_forge_repos
          WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND account_external_id = ?4
            AND repo_id = ?5",
    )
    .bind(in_scope)
    .bind(sync.forge)
    .bind(sync.host)
    .bind(sync.account_external_id)
    .bind(repo.repo_id)
    .fetch_optional(&mut *c)
    .await?;
    sqlx::query(
        "INSERT INTO project_forge_repos (scope_id, project_id, forge, host,
                                          account_external_id, repo_id, full_name, visible,
                                          archived_upstream, first_seen_at, last_seen_at,
                                          gone_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?9, NULL)
         ON CONFLICT (scope_id, forge, host, account_external_id, repo_id) DO UPDATE
            SET project_id = excluded.project_id, full_name = excluded.full_name,
                visible = 1, archived_upstream = excluded.archived_upstream,
                last_seen_at = excluded.last_seen_at, gone_at = NULL",
    )
    .bind(in_scope)
    .bind(&project)
    .bind(sync.forge)
    .bind(sync.host)
    .bind(sync.account_external_id)
    .bind(repo.repo_id)
    .bind(&repo.full_name)
    .bind(repo.archived)
    .bind(&now)
    .execute(&mut *c)
    .await?;
    // A repository renamed on the forge resolved through its link: its new key becomes an
    // alias of the project, unless a live project or an alias holds the key already (then
    // the key resolved before the link did, or the alias is in place).
    let aliased = sqlx::query(
        "INSERT INTO project_aliases (scope_id, id, key, project_id, created_at)
         SELECT ?1, ?2, ?3, ?4, ?5
          WHERE NOT EXISTS (SELECT 1 FROM projects
                             WHERE scope_id = ?1 AND key = ?3 AND merged_into IS NULL)
            AND NOT EXISTS (SELECT 1 FROM project_aliases WHERE scope_id = ?1 AND key = ?3)",
    )
    .bind(in_scope)
    .bind(ProjectId::new().to_string())
    .bind(&repo.key)
    .bind(&project)
    .bind(&now)
    .execute(&mut *c)
    .await?;
    out.renamed += aliased.rows_affected();
    match (created, was) {
        (true, _) => out.created += 1,
        (false, None) => out.linked += 1,
        (false, Some((0, _))) => out.back += 1,
        (false, Some((_, archived))) => {
            out.refreshed += 1;
            if archived != repo.archived {
                out.archived_changed += 1;
            }
        }
    }
    Ok(())
}

/// What `adopt_project` and `move_project` read of the local project they move.
struct LocalRow {
    key: String,
    host: Option<String>,
    folder: Option<String>,
}

impl LocalRow {
    fn from(row: &SqliteRow) -> StoreResult<Self> {
        Ok(Self {
            key: row.try_get("key")?,
            host: row.try_get("local_host")?,
            folder: row.try_get("local_folder")?,
        })
    }
}

/// Records that local project `local`'s key and folder now lead to `to` (id text), so old
/// references and the folder's next session resolve there.
async fn record_local_alias(
    c: &mut SqliteConnection,
    in_scope: &str,
    local: &LocalRow,
    to: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO project_aliases (scope_id, id, key, project_id, local_host,
                                      local_folder, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(in_scope)
    .bind(ProjectId::new().to_string())
    .bind(&local.key)
    .bind(to)
    .bind(&local.host)
    .bind(&local.folder)
    .bind(ts::enc(now))
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The merge both an adoption onto an existing project and a manual move make: the local
/// project `src`'s key and folder lead to `dst`, then `merge_project` folds it in.
async fn fold_local(
    c: &mut SqliteConnection,
    in_scope: &str,
    src: &str,
    local: &LocalRow,
    dst: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    record_local_alias(&mut *c, in_scope, local, dst, now).await?;
    merge_project(c, in_scope, src, dst, now).await
}

/// Moves everything of project `src` into `dst` (both ids as text) and leaves `src` as a
/// redirect row (`merged_into`, key `merged/<id>`). An agent of `src` whose host and harness
/// `dst` already has is folded into that agent; the others move with their cursors.
///
/// **Rule:** every write that stores a project or agent id resolves `merged_into` (the
/// `live_*` helpers, or `COALESCE` in the statement) inside the transaction that stores it:
/// messages (project, project and agent recipients, sender), tasks (project, participating
/// projects, creator), claims and owners, event actors, agents' home projects and cursors,
/// sessions. A write transaction here takes the database's write lock up front, so no
/// adoption can land between that resolution and the insert. A value that slipped past
/// the services (an id resolved before the merge committed) therefore never lands on a
/// retired row.
async fn merge_project(
    c: &mut SqliteConnection,
    in_scope: &str,
    src: &str,
    dst: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let run = |sql: &'static str| sqlx::query(sql).bind(in_scope).bind(src).bind(dst);
    // First, while every cursor still points at `src`, give each of its agents a recipient
    // row for every project or task message still due to it: once messages and cursors move
    // (or an agent is folded into one whose cursor is further on), `seq > acked_seq` would
    // no longer find them, and unread mail would vanish. The target's agents (the survivors
    // of any fold) get theirs too, while each is still a separate recipient: "already has a
    // receipt" is per original recipient, so one agent's acked copy never stands in for
    // another's pending one.
    let agents: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM agents WHERE scope_id = ?1 AND (project_id = ?2 OR project_id = ?3)",
    )
    .bind(in_scope)
    .bind(src)
    .bind(dst)
    .fetch_all(&mut *c)
    .await?;
    for agent in &agents {
        materialize_agent(&mut *c, in_scope, agent).await?;
    }
    run("UPDATE tasks SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2")
        .execute(&mut *c)
        .await?;
    super::task_flow::move_task_flow_project(&mut *c, in_scope, src, dst).await?;
    run("UPDATE delegations SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2")
        .execute(&mut *c)
        .await?;
    run("UPDATE session_handoffs SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2")
        .execute(&mut *c)
        .await?;
    run(
        "DELETE FROM task_projects WHERE scope_id = ?1 AND project_id = ?2
           AND task_id IN (SELECT task_id FROM task_projects WHERE scope_id = ?1
             AND project_id = ?3)",
    )
    .execute(&mut *c)
    .await?;
    run("UPDATE task_projects SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2")
        .execute(&mut *c)
        .await?;
    // A participating project that is now the lead project is not listed twice.
    sqlx::query(
        "DELETE FROM task_projects
         WHERE scope_id = ?1 AND project_id = (SELECT t.project_id FROM tasks t
           WHERE t.scope_id = ?1 AND t.id = task_projects.task_id)",
    )
    .bind(in_scope)
    .execute(&mut *c)
    .await?;
    run("UPDATE messages SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2")
        .execute(&mut *c)
        .await?;
    run(
        "UPDATE messages SET to_id = ?3 WHERE scope_id = ?1 AND to_kind = 'project' AND to_id = ?2",
    )
    .execute(&mut *c)
    .await?;

    let pairs = sqlx::query(
        "SELECT a.id AS from_id, b.id AS to_id FROM agents a
           LEFT JOIN agents b ON b.scope_id = ?1 AND b.project_id = ?3 AND b.host = a.host
             AND b.harness = a.harness
          WHERE a.scope_id = ?1 AND a.project_id = ?2",
    )
    .bind(in_scope)
    .bind(src)
    .bind(dst)
    .fetch_all(&mut *c)
    .await?;
    for row in pairs {
        let from: String = row.try_get("from_id")?;
        let to: Option<String> = row.try_get("to_id")?;
        let Some(to) = to else {
            sqlx::query("UPDATE agents SET project_id = ?3 WHERE scope_id = ?1 AND id = ?2")
                .bind(in_scope)
                .bind(&from)
                .bind(dst)
                .execute(&mut *c)
                .await?;
            // Its due mail is materialised above; like a new agent of `dst`, it starts after
            // the newest message rather than inheriting `dst`'s history.
            sqlx::query(
                "UPDATE agent_cursors
                    SET project_id = ?3,
                        acked_seq = (SELECT COALESCE(MAX(seq), 0) FROM messages WHERE scope_id = ?1)
                  WHERE scope_id = ?1 AND agent_id = ?2 AND project_id = ?4",
            )
            .bind(in_scope)
            .bind(&from)
            .bind(dst)
            .bind(src)
            .execute(&mut *c)
            .await?;
            continue;
        };
        // Folded mail becomes visible to the survivor after its cursor may have advanced
        // beyond these receipts. Re-sequence every pending receipt in this fold lineage so
        // the survivor receives it after its current checkpoint; acknowledged history stays
        // unchanged. The SQLite write transaction serializes this with inbox assignment.
        sqlx::query(
            "UPDATE message_recipients SET inbox_seq = NULL
              WHERE scope_id = ?1 AND acked_at IS NULL AND recipient_session_id IS NULL
                AND recipient_agent_id IN (SELECT id FROM agents
                    WHERE scope_id = ?1 AND (id = ?2 OR merged_into = ?2))",
        )
        .bind(in_scope)
        .bind(&from)
        .execute(&mut *c)
        .await?;
        for sql in [
            // The folded id keeps resolving to the survivor (and so do ids folded into it).
            "UPDATE agents SET merged_into = ?3 WHERE scope_id = ?1 AND (id = ?2
             OR merged_into = ?2)",
            // Live state follows the survivor: running sessions, and who holds or created a
            // task (what claims and thread delivery check). History and mail are never
            // rewritten: task events, messages and receipts keep the folded id, which reads
            // resolve through `agents.merged_into` (labels, the survivor's inbox).
            "UPDATE sessions SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
            "UPDATE delegations SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
            "UPDATE session_handoffs SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
            "UPDATE file_reservations SET agent_id = ?3 WHERE scope_id = ?1 AND agent_id = ?2",
            "UPDATE tasks SET owner_agent_id = ?3 WHERE scope_id = ?1 AND owner_agent_id = ?2",
            "UPDATE tasks SET created_by_agent_id = ?3 WHERE scope_id = ?1
             AND created_by_agent_id = ?2",
            "DELETE FROM agent_cursors WHERE scope_id = ?1 AND agent_id = ?2",
        ] {
            sqlx::query(sql)
                .bind(in_scope)
                .bind(&from)
                .bind(&to)
                .execute(&mut *c)
                .await?;
        }
    }
    sqlx::query("DELETE FROM agent_cursors WHERE scope_id = ?1 AND project_id = ?2")
        .bind(in_scope)
        .bind(src)
        .execute(&mut *c)
        .await?;
    carry_settings(&mut *c, in_scope, src, dst, now).await?;
    run("UPDATE project_aliases SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2")
        .execute(&mut *c)
        .await?;
    merge_delivery(&mut *c, in_scope, src, dst).await?;
    run("UPDATE projects SET merged_into = ?3 WHERE scope_id = ?1 AND merged_into = ?2")
        .execute(&mut *c)
        .await?;
    run(
        "UPDATE projects SET key = 'merged/' || id, merged_into = ?3, local_host = NULL,
            local_folder = NULL, adopt_key = NULL
         WHERE scope_id = ?1 AND id = ?2",
    )
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// Moves the folded project `src`'s settings to `dst` (both scopes are project ids): a key
/// `dst` does not set takes `src`'s value, a key both set keeps `dst`'s. Each change is
/// recorded (actor `merge`): every `src` row as cleared there, every carried row as set on
/// `dst`.
async fn carry_settings(
    c: &mut SqliteConnection,
    in_scope: &str,
    src: &str,
    dst: &str,
    now: OffsetDateTime,
) -> StoreResult<()> {
    for sql in [
        "INSERT INTO setting_events (scope_id, scope, key, value, previous, at, actor)
         SELECT scope_id, ?2, key, NULL, value, ?4, 'merge' FROM settings WHERE scope_id = ?1
           AND scope = ?2
          ORDER BY key",
        "INSERT INTO setting_events (scope_id, scope, key, value, previous, at, actor)
         SELECT s.scope_id, ?3, s.key, s.value, NULL, ?4, 'merge' FROM settings s
          WHERE s.scope_id = ?1 AND s.scope = ?2
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope_id = ?1 AND d.scope = ?3
              AND d.key = s.key)
          ORDER BY s.key",
        "UPDATE settings SET scope = ?3
          WHERE scope_id = ?1 AND scope = ?2
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope_id = ?1 AND d.scope = ?3
              AND d.key = settings.key)",
        "DELETE FROM settings WHERE scope_id = ?1 AND scope = ?2",
    ] {
        sqlx::query(sql)
            .bind(in_scope)
            .bind(src)
            .bind(dst)
            .bind(ts::enc(now))
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// `merge_project`'s delivery part. The surviving project keeps its own stage settings; one
/// without any takes the folded project's stages (with its own repo and sources, derived
/// from its key). PR links, the signal log, release versions and the webhook follow; where
/// the survivor already has the same delivery id, version or a webhook, its own wins (the
/// folded signal keeps its row without the delivery id). The caller recomputes the
/// survivor's `delivering` tasks against its stages after the commit.
async fn merge_delivery(
    c: &mut SqliteConnection,
    in_scope: &str,
    src: &str,
    dst: &str,
) -> StoreResult<()> {
    let folded = sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE scope_id = ?1 AND project_id = ?2"
    ))
    .bind(in_scope)
    .bind(src)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()?;
    let survivor_has: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM project_delivery WHERE scope_id = ?1 AND project_id = ?2)",
    )
    .bind(in_scope)
    .bind(dst)
    .fetch_one(&mut *c)
    .await?;
    if let Some(from) = folded
        && !survivor_has
    {
        let project = sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE scope_id = ?1 AND id = ?2"
        ))
        .bind(in_scope)
        .bind(dst)
        .fetch_one(&mut *c)
        .await?;
        let project = project_from(&project)?;
        let d = ProjectDelivery {
            stages: from.stages,
            ..ProjectDelivery::defaults(&project, from.updated_at)
        };
        upsert_delivery(&mut *c, in_scope, &d).await?;
    }
    for sql in [
        "DELETE FROM project_delivery WHERE scope_id = ?1 AND project_id = ?2",
        "UPDATE task_prs SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2",
        "UPDATE delivery_signals
            SET project_id = ?3,
                delivery_id = CASE WHEN delivery_id IN (SELECT d.delivery_id
                                                          FROM delivery_signals d
                                                         WHERE d.scope_id = ?1 AND d.project_id = ?3
                                                           AND d.delivery_id IS NOT NULL)
                                   THEN NULL ELSE delivery_id END
          WHERE scope_id = ?1 AND project_id = ?2",
        "DELETE FROM delivery_versions WHERE scope_id = ?1 AND project_id = ?2
           AND version IN (SELECT version FROM delivery_versions WHERE scope_id = ?1
             AND project_id = ?3)",
        "UPDATE delivery_versions SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2",
        "DELETE FROM scope_keys /* unscoped: pre-scope lookup */
          WHERE kind = 'hook'
            AND hash IN (SELECT hook_id FROM delivery_hooks WHERE scope_id = ?1 AND project_id = ?2
                            AND EXISTS (SELECT 1 FROM delivery_hooks WHERE scope_id = ?1
                              AND project_id = ?3))",
        "DELETE FROM delivery_hooks WHERE scope_id = ?1 AND project_id = ?2
           AND EXISTS (SELECT 1 FROM delivery_hooks WHERE scope_id = ?1 AND project_id = ?3)",
        "UPDATE delivery_hooks SET project_id = ?3 WHERE scope_id = ?1 AND project_id = ?2",
        "DELETE FROM github_health WHERE scope_id = ?1 AND scope = ?2",
    ] {
        sqlx::query(sql)
            .bind(in_scope)
            .bind(src)
            .bind(dst)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// `materialize` for the agent `agent` (id text).
async fn materialize_agent(
    conn: &mut SqliteConnection,
    in_scope: &str,
    agent: &str,
) -> StoreResult<()> {
    materialize_for(conn, in_scope, Some(agent)).await
}

impl SqliteStore {
    pub(super) async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        let in_scope = self.db.scope();
        if let Some(p) = self.get_project_by_key(key).await? {
            return Ok(p);
        }
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO projects (scope_id, id, key, display_name, created_at) VALUES (?1, ?2,
                                   ?3, ?4, ?5)
             ON CONFLICT (scope_id, key) DO NOTHING",
        )
        .bind(in_scope)
        .bind(ProjectId::new().to_string())
        .bind(key)
        .bind(display_name)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_project_by_key(key)
            .await?
            .ok_or(StoreError::NotFound("project"))
    }

    pub(super) async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        let in_scope = self.db.scope();
        // A live key first; else an adopted local key resolves to where it moved.
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE scope_id = ?1 AND id = COALESCE(
                 (SELECT id FROM projects WHERE scope_id = ?1 AND key = ?2 AND merged_into IS NULL),
                 (SELECT project_id FROM project_aliases WHERE scope_id = ?1 AND key = ?2
                   ORDER BY created_at DESC, id DESC LIMIT 1))"
        ))
        .bind(in_scope)
        .bind(key)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    pub(super) async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>> {
        let in_scope = self.db.scope();
        // A merged project's id resolves to the project it was merged into.
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE scope_id = ?1 AND id = COALESCE((SELECT merged_into FROM projects
               WHERE scope_id = ?1 AND id = ?2), ?2)"
        ))
        .bind(in_scope)
        .bind(id.to_string())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    pub(super) async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE scope_id = ?1 AND merged_into IS NULL ORDER BY key"
        ))
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(project_from)
        .collect()
    }

    pub(super) async fn project_activity(&self) -> StoreResult<Vec<ProjectActivity>> {
        let in_scope = self.db.scope();
        let rows = sqlx::query(
            "SELECT p.id, p.display_name, p.key,
                    NULLIF(MAX(
                        COALESCE((SELECT MAX(t.created_at) FROM tasks t
                                   WHERE t.scope_id = ?1 AND t.project_id = p.id), ''),
                        COALESCE((SELECT MAX(t.updated_at) FROM tasks t
                                   WHERE t.scope_id = ?1 AND t.project_id = p.id), ''),
                        COALESCE((SELECT MAX(m.created_at) FROM messages m
                                   WHERE m.scope_id = ?1 AND m.project_id = p.id), ''),
                        COALESCE((SELECT MAX(pr.checked_at) FROM task_prs pr
                                   WHERE pr.scope_id = ?1 AND pr.project_id = p.id
                                     AND pr.checked_at IS NOT NULL), '')
                    ), '') AS latest_at
             FROM projects p
             WHERE p.scope_id = ?1 AND p.merged_into IS NULL
             ORDER BY latest_at DESC, p.display_name, p.key",
        )
        .bind(in_scope)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                let latest_at = row
                    .try_get::<Option<String>, _>("latest_at")?
                    .map(|value| ts::dec(&value))
                    .transpose()?;
                Ok(ProjectActivity {
                    project_id: uuid_of(row.try_get("id")?)?,
                    project_name: row.try_get("display_name")?,
                    project_key: row.try_get("key")?,
                    latest_at,
                })
            })
            .collect()
    }

    pub(super) async fn local_project(
        &self,
        host: &str,
        folder: &str,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        let in_scope = self.db.scope();
        if let Some(p) = self.find_local_project(host, folder).await? {
            return Ok(p);
        }
        let adopted: Option<String> = sqlx::query_scalar(
            "SELECT project_id FROM project_aliases WHERE scope_id = ?1 AND local_host = ?2
             AND local_folder = ?3
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(in_scope)
        .bind(host)
        .bind(folder)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        if let Some(id) = adopted {
            return self
                .get_project(uuid_of(&id)?)
                .await?
                .ok_or(StoreError::NotFound("project"));
        }
        // The plain key first; if another project has it, the folder-suffixed one, then numbered
        // ones (`local_key_candidates`). Either
        // insert may lose a race to the same folder, which the lookup below then finds.
        for candidate in crate::store::local_key_candidates(key, folder) {
            let mut tx = self.db.write().await?;
            sqlx::query(
                "INSERT INTO projects (scope_id, id, key, display_name, created_at, local_host,
                                       local_folder)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO NOTHING",
            )
            .bind(in_scope)
            .bind(ProjectId::new().to_string())
            .bind(&candidate)
            .bind(display_name)
            .bind(ts::enc(now))
            .bind(host)
            .bind(folder)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            if let Some(p) = self.find_local_project(host, folder).await? {
                return Ok(p);
            }
        }
        Err(StoreError::NotFound("project"))
    }

    pub(super) async fn find_local_project(
        &self,
        host: &str,
        folder: &str,
    ) -> StoreResult<Option<Project>> {
        let in_scope = self.db.scope();
        // The live local project of this (host, folder); else one an alias of this (host,
        // folder) points at that is still local (its machine was renamed, see
        // `rename_host`): an adoption's aliases point at a git project and do not count.
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE scope_id = ?1 AND id = COALESCE(
                 (SELECT p.id FROM projects p
                   WHERE p.scope_id = ?1 AND p.local_host = ?2 AND p.local_folder = ?3
                     AND p.merged_into IS NULL),
                 (SELECT a.project_id FROM project_aliases a
                    JOIN projects p ON p.scope_id = ?1 AND p.id = a.project_id
                   WHERE a.scope_id = ?1 AND a.local_host = ?2 AND a.local_folder = ?3
                     AND p.merged_into IS NULL AND p.local_folder IS NOT NULL
                   ORDER BY a.created_at DESC, a.id DESC LIMIT 1))"
        ))
        .bind(in_scope)
        .bind(host)
        .bind(folder)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    pub(super) async fn local_route_is_mine(
        &self,
        host: &str,
        folder: &str,
        token: TokenId,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        // The project `local_project` would find for (host, folder), in its order: the live
        // local project, else the newest alias to a still-local project, else the newest
        // alias of any kind (an adoption's). A session of any token of the machine counts
        // (a re-login's older tokens still run bridges).
        let mut c = self.db.read().await?;
        let family = super::hosts::machine_family(&mut c, token).await?;
        let fam = serde_json::to_string(&family).map_err(|e| StoreError::Corrupt(e.to_string()))?;
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM sessions s JOIN agents g ON g.scope_id = ?1 AND g.id = s.agent_id
                  WHERE s.scope_id = ?1 AND s.token_id IN (SELECT value FROM json_each(?4))
                    AND g.project_id = COALESCE(
                        (SELECT p.id FROM projects p
                          WHERE p.scope_id = ?1 AND p.local_host = ?2 AND p.local_folder = ?3
                            AND p.merged_into IS NULL),
                        (SELECT x.project_id FROM project_aliases x
                           JOIN projects p ON p.scope_id = ?1 AND p.id = x.project_id
                          WHERE x.scope_id = ?1 AND x.local_host = ?2 AND x.local_folder = ?3
                            AND p.merged_into IS NULL AND p.local_folder IS NOT NULL
                          ORDER BY x.created_at DESC, x.id DESC LIMIT 1),
                        (SELECT x.project_id FROM project_aliases x
                          WHERE x.scope_id = ?1 AND x.local_host = ?2 AND x.local_folder = ?3
                          ORDER BY x.created_at DESC, x.id DESC LIMIT 1)))",
        )
        .bind(in_scope)
        .bind(host)
        .bind(folder)
        .bind(fam)
        .fetch_one(&mut *c)
        .await?)
    }

    pub(super) async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE projects SET adopt_key = ?2
             WHERE scope_id = ?1 AND id = ?3 AND local_folder IS NOT NULL AND key <> ?2
               AND adopt_key IS NOT ?2",
        )
        .bind(in_scope)
        .bind(key)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn adopt_project(
        &self,
        id: ProjectId,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Adoption> {
        let in_scope = self.db.scope();
        let src = id.to_string();
        let mut tx = self.db.write().await?;
        let row = sqlx::query(
            "SELECT key, local_host, local_folder, adopt_key FROM projects
             WHERE scope_id = ?1 AND id = ?2 AND merged_into IS NULL AND local_folder IS NOT NULL
               AND adopt_key IS NOT NULL",
        )
        .bind(in_scope)
        .bind(&src)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("project"))?;
        let local = LocalRow::from(&row)?;
        let new_key: String = row.try_get("adopt_key")?;
        let target: Option<String> = sqlx::query_scalar(
            "SELECT id FROM projects WHERE scope_id = ?1 AND key = ?2 AND merged_into IS NULL
             AND id <> ?3",
        )
        .bind(in_scope)
        .bind(&new_key)
        .bind(&src)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(dst) = target else {
            record_local_alias(&mut tx, in_scope, &local, &src, now).await?;
            sqlx::query(
                "UPDATE projects SET key = ?2, display_name = ?3, local_host = NULL,
                        local_folder = NULL, adopt_key = NULL
                 WHERE scope_id = ?1 AND id = ?4",
            )
            .bind(in_scope)
            .bind(&new_key)
            .bind(display_name)
            .bind(&src)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            let p = self
                .get_project(id)
                .await?
                .ok_or(StoreError::NotFound("project"))?;
            return Ok(Adoption::Renamed(p));
        };
        fold_local(&mut tx, in_scope, &src, &local, &dst, now).await?;
        tx.commit().await?;
        let p = self
            .get_project(uuid_of(&dst)?)
            .await?
            .ok_or(StoreError::NotFound("project"))?;
        Ok(Adoption::Merged(p))
    }

    pub(super) async fn move_project(
        &self,
        id: ProjectId,
        target: ProjectId,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        let in_scope = self.db.scope();
        let src = id.to_string();
        let dst = target.to_string();
        // The write transaction holds the database's write lock, so both guards and the
        // fold see one state: of two racing moves (or a move and an adoption), the second
        // finds the source already retired.
        let mut tx = self.db.write().await?;
        let row = sqlx::query(
            "SELECT key, local_host, local_folder FROM projects
             WHERE scope_id = ?1 AND id = ?2 AND merged_into IS NULL AND local_host IS NOT NULL",
        )
        .bind(in_scope)
        .bind(&src)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("project"))?;
        let local = LocalRow::from(&row)?;
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM projects
              WHERE scope_id = ?1 AND id = ?2 AND id <> ?3 AND merged_into IS NULL
                AND local_host IS NULL AND local_folder IS NULL)",
        )
        .bind(in_scope)
        .bind(&dst)
        .bind(&src)
        .fetch_one(&mut *tx)
        .await?;
        if !live {
            return Err(StoreError::NotFound("target project"));
        }
        fold_local(&mut tx, in_scope, &src, &local, &dst, now).await?;
        tx.commit().await?;
        self.get_project(target)
            .await?
            .ok_or(StoreError::NotFound("target project"))
    }

    pub(super) async fn sync_forge_repos(
        &self,
        sync: ForgeRepoSync<'_>,
    ) -> StoreResult<ForgeRepoSyncOutcome> {
        let in_scope = self.db.scope();
        let mut out = ForgeRepoSyncOutcome::default();
        for chunk in sync.repos.chunks(FORGE_SYNC_CHUNK) {
            let mut tx = self.db.write().await?;
            for repo in chunk {
                if is_local_key(&repo.key) {
                    out.skipped_local += 1;
                    continue;
                }
                sync_forge_repo(&mut tx, in_scope, &sync, repo, &mut out).await?;
            }
            tx.commit().await?;
        }
        if sync.complete {
            let mut tx = self.db.write().await?;
            let gone = sqlx::query(
                "UPDATE project_forge_repos SET visible = 0, gone_at = ?5
                  WHERE scope_id = ?1 AND forge = ?2 AND host = ?3 AND account_external_id = ?4
                    AND visible = 1 AND last_seen_at < ?6",
            )
            .bind(in_scope)
            .bind(sync.forge)
            .bind(sync.host)
            .bind(sync.account_external_id)
            .bind(ts::enc(sync.now))
            .bind(ts::enc(sync.run_started))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            out.gone = gone.rows_affected();
        }
        Ok(out)
    }

    pub(super) async fn set_project_hidden(
        &self,
        id: ProjectId,
        hidden: bool,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        // A merged project's id names the project it was merged into, as `get_project`.
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE projects
                SET hidden_at = CASE WHEN ?3 THEN COALESCE(hidden_at, ?4) END
              WHERE scope_id = ?1 AND id = COALESCE((SELECT merged_into FROM projects
                WHERE scope_id = ?1 AND id = ?2), ?2)",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(hidden)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("project"));
        }
        Ok(())
    }

    pub(super) async fn list_project_forge_links(
        &self,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<ProjectForgeLink>> {
        let in_scope = self.db.scope();
        // A merged project's id names its survivor, as `get_project`.
        let rows = sqlx::query(
            "SELECT f.project_id, f.forge, f.host, f.account_external_id, a.account_login,
                    a.account_kind, f.repo_id, f.full_name, f.visible, f.archived_upstream,
                    f.first_seen_at, f.last_seen_at, f.gone_at
               FROM project_forge_repos f
               LEFT JOIN forge_accounts a
                 ON a.scope_id = ?1 AND a.forge = f.forge AND a.host = f.host
                AND a.external_id = f.account_external_id
              WHERE f.scope_id = ?1
                AND (?2 IS NULL OR f.project_id = COALESCE((SELECT merged_into FROM projects
                      WHERE scope_id = ?1 AND id = ?2), ?2))
              ORDER BY f.project_id, f.visible DESC, f.last_seen_at DESC, f.repo_id",
        )
        .bind(in_scope)
        .bind(project.map(|p| p.to_string()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(ProjectForgeLink {
                    project_id: uuid_of(row.try_get("project_id")?)?,
                    forge: row.try_get("forge")?,
                    host: row.try_get("host")?,
                    account_external_id: row.try_get("account_external_id")?,
                    account_login: row.try_get("account_login")?,
                    account_kind: row.try_get("account_kind")?,
                    repo_id: row.try_get("repo_id")?,
                    full_name: row.try_get("full_name")?,
                    visible: row.try_get::<i64, _>("visible")? != 0,
                    archived_upstream: row.try_get::<i64, _>("archived_upstream")? != 0,
                    first_seen_at: ts::dec(row.try_get("first_seen_at")?)?,
                    last_seen_at: ts::dec(row.try_get("last_seen_at")?)?,
                    gone_at: opt_ts(row, "gone_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn rename_project(
        &self,
        id: ProjectId,
        display_name: &str,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let done =
            sqlx::query("UPDATE projects SET display_name = ?2 WHERE scope_id = ?1 AND id = ?3")
                .bind(in_scope)
                .bind(display_name)
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("project"));
        }
        Ok(())
    }
}
