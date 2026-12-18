//! Projects: first contact, local projects, adoption and the fold of one project into another.

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::domain::{Adoption, Project, ProjectDelivery, ProjectId, ProjectSource, TokenId};
use crate::store::{
    FORGE_SYNC_CHUNK, ForgeRepoSeen, ForgeRepoSync, ForgeRepoSyncOutcome, ProjectActivity,
    ProjectForgeLink, StoreError, StoreResult, is_local_key,
};

use super::PostgresStore;
use super::common::{
    MERGE_LOCK, delivery_from, materialize_for, scope_lock, task_lock, upsert_delivery,
};

fn project_from(row: &PgRow) -> StoreResult<Project> {
    Ok(Project {
        id: row.try_get::<Uuid, _>("id")?.into(),
        key: row.try_get("key")?,
        display_name: row.try_get("display_name")?,
        created_at: row.try_get("created_at")?,
        source: ProjectSource::of(
            row.try_get("app_account")?,
            row.try_get::<Option<&str>, _>("local_host")?,
        ),
        local_host: row.try_get("local_host")?,
        adopt_key: row.try_get("adopt_key")?,
        hidden_at: row.try_get("hidden_at")?,
        app_visible: row.try_get("app_visible")?,
    })
}

/// The columns `project_from` reads (a macro so queries can `concat!` it statically), from
/// `FROM projects` (unaliased). As SQLite's: the account of the most recently seen visible
/// forge link and whether any link is visible, aggregated in the same statement.
macro_rules! project_cols {
    () => {
        "id, key, display_name, created_at, local_host, adopt_key, hidden_at,
         (SELECT COALESCE(a.account_login, f.account_external_id)
            FROM project_forge_repos f
            LEFT JOIN forge_accounts a
              ON a.scope_id = f.scope_id AND a.forge = f.forge AND a.host = f.host
             AND a.external_id = f.account_external_id
           WHERE f.scope_id = projects.scope_id AND f.project_id = projects.id
           ORDER BY f.visible DESC, f.last_seen_at DESC, f.repo_id LIMIT 1) AS app_account,
         (SELECT bool_or(f.visible) FROM project_forge_repos f
           WHERE f.scope_id = projects.scope_id AND f.project_id = projects.id) AS app_visible"
    };
}

/// As SQLite's: the live project of the key, else an alias's, else the most recently seen
/// link of the repository id under any account (renames and transfers keep their project);
/// merged projects resolve to their survivor.
async fn resolve_forge_project(
    c: &mut PgConnection,
    sync: &ForgeRepoSync<'_>,
    repo: &ForgeRepoSeen,
) -> StoreResult<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(p.merged_into, p.id) FROM projects p
          WHERE p.id = COALESCE(
              (SELECT id FROM projects WHERE key = $1 AND merged_into IS NULL),
              (SELECT project_id FROM project_aliases WHERE key = $1
                ORDER BY created_at DESC, id DESC LIMIT 1),
              (SELECT project_id FROM project_forge_repos
                WHERE forge = $2 AND host = $3 AND repo_id = $4
                ORDER BY last_seen_at DESC, account_external_id LIMIT 1))",
    )
    .bind(&repo.key)
    .bind(sync.forge)
    .bind(sync.host)
    .bind(repo.repo_id)
    .fetch_optional(&mut *c)
    .await?)
}

/// One listed repository: resolve or create its project, then upsert its link.
async fn sync_forge_repo(
    c: &mut PgConnection,
    sync: &ForgeRepoSync<'_>,
    repo: &ForgeRepoSeen,
    out: &mut ForgeRepoSyncOutcome,
) -> StoreResult<()> {
    let mut created = false;
    let project = match resolve_forge_project(c, sync, repo).await? {
        Some(id) => id,
        None => {
            // A racing insert of the same key wins; the lookup below then finds its row (or,
            // for a retired project holding the key, its survivor).
            let inserted: Option<Uuid> = sqlx::query_scalar(
                "INSERT INTO projects (id, key, display_name, created_at)
                 VALUES ($1, $2, $3, $4) ON CONFLICT (scope_id, key) DO NOTHING RETURNING id",
            )
            .bind(ProjectId::new().as_uuid())
            .bind(&repo.key)
            .bind(&repo.display_name)
            .bind(sync.now)
            .fetch_optional(&mut *c)
            .await?;
            created = inserted.is_some();
            sqlx::query_scalar("SELECT COALESCE(merged_into, id) FROM projects WHERE key = $1")
                .bind(&repo.key)
                .fetch_one(&mut *c)
                .await?
        }
    };
    let was: Option<(bool, bool)> = sqlx::query_as(
        "SELECT visible, archived_upstream FROM project_forge_repos
          WHERE forge = $1 AND host = $2 AND account_external_id = $3 AND repo_id = $4
          FOR UPDATE",
    )
    .bind(sync.forge)
    .bind(sync.host)
    .bind(sync.account_external_id)
    .bind(repo.repo_id)
    .fetch_optional(&mut *c)
    .await?;
    // `xmax = 0`: the row was inserted, not updated (a racing sync may have inserted it
    // after the read above).
    let inserted: bool = sqlx::query_scalar(
        "INSERT INTO project_forge_repos (project_id, forge, host, account_external_id,
                                          repo_id, full_name, visible, archived_upstream,
                                          first_seen_at, last_seen_at, gone_at)
         VALUES ($1, $2, $3, $4, $5, $6, true, $7, $8, $8, NULL)
         ON CONFLICT (scope_id, forge, host, account_external_id, repo_id) DO UPDATE
            SET project_id = excluded.project_id, full_name = excluded.full_name,
                visible = true, archived_upstream = excluded.archived_upstream,
                last_seen_at = excluded.last_seen_at, gone_at = NULL
         RETURNING (xmax = 0)",
    )
    .bind(project)
    .bind(sync.forge)
    .bind(sync.host)
    .bind(sync.account_external_id)
    .bind(repo.repo_id)
    .bind(&repo.full_name)
    .bind(repo.archived)
    .bind(sync.now)
    .fetch_one(&mut *c)
    .await?;
    // As SQLite's: a repository renamed on the forge resolved through its link, so its new
    // key becomes an alias of the project unless a live project or an alias holds it.
    let aliased = sqlx::query(
        "INSERT INTO project_aliases (id, key, project_id, created_at)
         SELECT $1, $2, $3, $4
          WHERE NOT EXISTS (SELECT 1 FROM projects WHERE key = $2 AND merged_into IS NULL)
            AND NOT EXISTS (SELECT 1 FROM project_aliases WHERE key = $2)",
    )
    .bind(ProjectId::new().as_uuid())
    .bind(&repo.key)
    .bind(project)
    .bind(sync.now)
    .execute(&mut *c)
    .await?;
    out.renamed += aliased.rows_affected();
    match (created, inserted, was) {
        (true, _, _) => out.created += 1,
        (false, true, _) => out.linked += 1,
        (false, false, Some((false, _))) => out.back += 1,
        (false, false, was) => {
            out.refreshed += 1;
            if was.is_some_and(|(_, archived)| archived != repo.archived) {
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
    fn from(row: &PgRow) -> StoreResult<Self> {
        Ok(Self {
            key: row.try_get("key")?,
            host: row.try_get("local_host")?,
            folder: row.try_get("local_folder")?,
        })
    }
}

/// Records that local project `local`'s key and folder now lead to `to`, so old references
/// and the folder's next session resolve there.
async fn record_local_alias(
    c: &mut PgConnection,
    local: &LocalRow,
    to: Uuid,
    now: OffsetDateTime,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO project_aliases (id, key, project_id, local_host, local_folder, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(ProjectId::new().as_uuid())
    .bind(&local.key)
    .bind(to)
    .bind(&local.host)
    .bind(&local.folder)
    .bind(now)
    .execute(&mut *c)
    .await?;
    Ok(())
}

/// The merge both an adoption onto an existing project and a manual move make: the local
/// project `src`'s key and folder lead to `dst`, then `merge_project` folds it in.
async fn fold_local(
    c: &mut PgConnection,
    src: Uuid,
    local: &LocalRow,
    dst: Uuid,
    now: OffsetDateTime,
) -> StoreResult<()> {
    record_local_alias(&mut *c, local, dst, now).await?;
    merge_project(c, src, dst, now).await
}

/// Moves everything of project `src` into `dst` and leaves `src` as a redirect row
/// (`merged_into`, key `merged/<id>`). An agent of `src` whose host and harness `dst`
/// already has is folded into that agent; the others move with their cursors.
///
/// **Rule:** every write that stores a project or agent id resolves `merged_into` (the
/// `live_*` helpers, or `COALESCE` in the statement) inside the transaction that stores it:
/// messages (project, project and agent recipients, sender), tasks (project, participating
/// projects, creator), claims and owners, event actors, agents' home projects and cursors,
/// sessions. Every write transaction takes `MERGE_LOCK` shared as its first statement (see
/// `begin`), and an adoption takes it exclusively (then `TASK_LOCK`) before it reads
/// anything, so a write's resolution and its insert never straddle a merge.
async fn merge_project(
    c: &mut PgConnection,
    src: Uuid,
    dst: Uuid,
    now: OffsetDateTime,
) -> StoreResult<()> {
    // First, while every cursor still points at `src`, give each of its agents a recipient
    // row for every project or task message still due to it: once messages and cursors move
    // (or an agent is folded into one whose cursor is further on), `seq > acked_seq` would
    // no longer find them, and unread mail would vanish. The target's agents (the survivors
    // of any fold) get theirs too, while each is still a separate recipient: "already has a
    // receipt" is per original recipient, so one agent's acked copy never stands in for
    // another's pending one.
    let agents: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM agents WHERE project_id = $1 OR project_id = $2")
            .bind(src)
            .bind(dst)
            .fetch_all(&mut *c)
            .await?;
    for agent in agents {
        materialize_for(&mut *c, Some(agent)).await?;
    }
    for sql in [
        "UPDATE tasks SET project_id = $2 WHERE project_id = $1",
        "UPDATE delegations SET project_id = $2 WHERE project_id = $1",
        "UPDATE session_handoffs SET project_id = $2 WHERE project_id = $1",
        "DELETE FROM task_projects WHERE project_id = $1
           AND task_id IN (SELECT task_id FROM task_projects WHERE project_id = $2)",
        "UPDATE task_projects SET project_id = $2 WHERE project_id = $1",
        "UPDATE messages SET project_id = $2 WHERE project_id = $1",
        "UPDATE messages SET to_id = $2 WHERE to_kind = 'project' AND to_id = $1",
    ] {
        sqlx::query(sql)
            .bind(src)
            .bind(dst)
            .execute(&mut *c)
            .await?;
    }
    super::task_flow::move_task_flow_project(&mut *c, src, dst).await?;
    // A participating project that is now the lead project is not listed twice.
    sqlx::query(
        "DELETE FROM task_projects tp USING tasks t
         WHERE t.id = tp.task_id AND tp.project_id = t.project_id",
    )
    .execute(&mut *c)
    .await?;

    let pairs = sqlx::query(
        "SELECT a.id AS from_id, b.id AS to_id FROM agents a
           LEFT JOIN agents b ON b.project_id = $2 AND b.host = a.host AND b.harness = a.harness
          WHERE a.project_id = $1",
    )
    .bind(src)
    .bind(dst)
    .fetch_all(&mut *c)
    .await?;
    for row in pairs {
        let from: Uuid = row.try_get("from_id")?;
        let to: Option<Uuid> = row.try_get("to_id")?;
        let Some(to) = to else {
            sqlx::query("UPDATE agents SET project_id = $2 WHERE id = $1")
                .bind(from)
                .bind(dst)
                .execute(&mut *c)
                .await?;
            // Its due mail is materialised above; like a new agent of `dst`, it starts after
            // the newest message rather than inheriting `dst`'s history.
            sqlx::query(
                "UPDATE agent_cursors
                    SET project_id = $2,
                        acked_seq = (SELECT COALESCE(MAX(seq), 0) FROM messages)
                  WHERE agent_id = $1 AND project_id = $3",
            )
            .bind(from)
            .bind(dst)
            .bind(src)
            .execute(&mut *c)
            .await?;
            continue;
        };
        // Folded mail becomes visible to the survivor after its cursor may have advanced
        // beyond these receipts. Re-sequence every pending receipt in this fold lineage so
        // the survivor receives it after its current checkpoint; acknowledged history stays
        // unchanged. The exclusive merge lock serializes this with inbox assignment.
        sqlx::query(
            "UPDATE message_recipients SET inbox_seq = NULL
              WHERE acked_at IS NULL AND recipient_session_id IS NULL
                AND recipient_agent_id IN (SELECT id FROM agents
                    WHERE id = $1 OR merged_into = $1)",
        )
        .bind(from)
        .execute(&mut *c)
        .await?;
        for sql in [
            // The folded id keeps resolving to the survivor (and so do ids folded into it).
            "UPDATE agents SET merged_into = $2 WHERE id = $1 OR merged_into = $1",
            // Live state follows the survivor: running sessions, and who holds or created a
            // task (what claims and thread delivery check). History and mail are never
            // rewritten: task events, messages and receipts keep the folded id, which reads
            // resolve through `agents.merged_into` (labels, the survivor's inbox).
            "UPDATE sessions SET agent_id = $2 WHERE agent_id = $1",
            "UPDATE delegations SET agent_id = $2 WHERE agent_id = $1",
            "UPDATE session_handoffs SET agent_id = $2 WHERE agent_id = $1",
            "UPDATE file_reservations SET agent_id = $2 WHERE agent_id = $1",
            "UPDATE tasks SET owner_agent_id = $2 WHERE owner_agent_id = $1",
            "UPDATE tasks SET created_by_agent_id = $2 WHERE created_by_agent_id = $1",
        ] {
            sqlx::query(sql)
                .bind(from)
                .bind(to)
                .execute(&mut *c)
                .await?;
        }
        sqlx::query("DELETE FROM agent_cursors WHERE agent_id = $1")
            .bind(from)
            .execute(&mut *c)
            .await?;
    }
    sqlx::query("DELETE FROM agent_cursors WHERE project_id = $1")
        .bind(src)
        .execute(&mut *c)
        .await?;
    merge_delivery(&mut *c, src, dst).await?;
    carry_settings(&mut *c, src, dst, now).await?;
    for sql in [
        "UPDATE project_aliases SET project_id = $2 WHERE project_id = $1",
        "UPDATE projects SET merged_into = $2 WHERE merged_into = $1",
        "UPDATE projects SET key = 'merged/' || id::text, merged_into = $2, local_host = NULL,
                local_folder = NULL, adopt_key = NULL
         WHERE id = $1",
    ] {
        sqlx::query(sql)
            .bind(src)
            .bind(dst)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

/// Moves the folded project `src`'s settings to `dst` (both scopes are project ids): a key
/// `dst` does not set takes `src`'s value, a key both set keeps `dst`'s. Each change is
/// recorded (actor `merge`): every `src` row as cleared there, every carried row as set on
/// `dst`. Runs inside the adoption, under `MERGE_LOCK` exclusive.
async fn carry_settings(
    c: &mut PgConnection,
    src: Uuid,
    dst: Uuid,
    now: OffsetDateTime,
) -> StoreResult<()> {
    let (src, dst) = (src.to_string(), dst.to_string());
    sqlx::query(
        "INSERT INTO setting_events (scope, key, value, previous, at, actor)
         SELECT $1, key, NULL::jsonb, value, $2, 'merge' FROM settings WHERE scope = $1 ORDER BY key",
    )
    .bind(&src)
    .bind(now)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "INSERT INTO setting_events (scope, key, value, previous, at, actor)
         SELECT $2, s.key, s.value, NULL::jsonb, $3, 'merge' FROM settings s
          WHERE s.scope = $1
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope = $2 AND d.key = s.key)
          ORDER BY s.key",
    )
    .bind(&src)
    .bind(&dst)
    .bind(now)
    .execute(&mut *c)
    .await?;
    sqlx::query(
        "UPDATE settings s SET scope = $2
          WHERE s.scope = $1
            AND NOT EXISTS (SELECT 1 FROM settings d WHERE d.scope = $2 AND d.key = s.key)",
    )
    .bind(&src)
    .bind(&dst)
    .execute(&mut *c)
    .await?;
    sqlx::query("DELETE FROM settings WHERE scope = $1")
        .bind(&src)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// `merge_project`'s delivery part (see the SQLite store's `merge_delivery`): the survivor
/// keeps its own stage settings, or takes the folded project's stages when it has none; PR
/// links, signals, versions and the webhook follow, the survivor's own winning a clash.
async fn merge_delivery(c: &mut PgConnection, src: Uuid, dst: Uuid) -> StoreResult<()> {
    let folded = sqlx::query(concat!(
        "SELECT ",
        delivery_cols!(),
        " FROM project_delivery WHERE project_id = $1"
    ))
    .bind(src)
    .fetch_optional(&mut *c)
    .await?
    .as_ref()
    .map(delivery_from)
    .transpose()?;
    let survivor_has: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM project_delivery WHERE project_id = $1)")
            .bind(dst)
            .fetch_one(&mut *c)
            .await?;
    if let Some(from) = folded
        && !survivor_has
    {
        let project = sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE id = $1"
        ))
        .bind(dst)
        .fetch_one(&mut *c)
        .await?;
        let project = project_from(&project)?;
        let d = ProjectDelivery {
            stages: from.stages,
            ..ProjectDelivery::defaults(&project, from.updated_at)
        };
        upsert_delivery(&mut *c, &d).await?;
    }
    for sql in [
        "DELETE FROM project_delivery WHERE project_id = $1",
        "UPDATE task_prs SET project_id = $2 WHERE project_id = $1",
        "UPDATE delivery_signals
            SET project_id = $2,
                delivery_id = CASE WHEN delivery_id IN (SELECT d.delivery_id
                                                          FROM delivery_signals d
                                                         WHERE d.project_id = $2
                                                           AND d.delivery_id IS NOT NULL)
                                   THEN NULL ELSE delivery_id END
          WHERE project_id = $1",
        "DELETE FROM delivery_versions WHERE project_id = $1
           AND version IN (SELECT version FROM delivery_versions WHERE project_id = $2)",
        "UPDATE delivery_versions SET project_id = $2 WHERE project_id = $1",
        "DELETE FROM scope_keys
          WHERE kind = 'hook'
            AND hash IN (SELECT hook_id FROM delivery_hooks WHERE project_id = $1
                            AND EXISTS (SELECT 1 FROM delivery_hooks WHERE project_id = $2))",
        "DELETE FROM delivery_hooks WHERE project_id = $1
           AND EXISTS (SELECT 1 FROM delivery_hooks WHERE project_id = $2)",
        "UPDATE delivery_hooks SET project_id = $2 WHERE project_id = $1",
        "DELETE FROM github_health WHERE scope = $1::text",
    ] {
        sqlx::query(sql)
            .bind(src)
            .bind(dst)
            .execute(&mut *c)
            .await?;
    }
    Ok(())
}

impl PostgresStore {
    pub(super) async fn upsert_project(
        &self,
        key: &str,
        display_name: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Project> {
        if let Some(p) = self.get_project_by_key(key).await? {
            return Ok(p);
        }
        let mut tx = self.db.write().await?;
        sqlx::query(
            "INSERT INTO projects (id, key, display_name, created_at) VALUES ($1, $2, $3, $4)
             ON CONFLICT (scope_id, key) DO NOTHING",
        )
        .bind(ProjectId::new().as_uuid())
        .bind(key)
        .bind(display_name)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_project_by_key(key)
            .await?
            .ok_or(StoreError::NotFound("project"))
    }

    pub(super) async fn get_project_by_key(&self, key: &str) -> StoreResult<Option<Project>> {
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE id = COALESCE(
                 (SELECT id FROM projects WHERE key = $1 AND merged_into IS NULL),
                 (SELECT project_id FROM project_aliases WHERE key = $1
                   ORDER BY created_at DESC, id DESC LIMIT 1))"
        ))
        .bind(key)
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    pub(super) async fn get_project(&self, id: ProjectId) -> StoreResult<Option<Project>> {
        // A merged project's id resolves to the project it was merged into.
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)"
        ))
        .bind(id.as_uuid())
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(project_from)
        .transpose()
    }

    pub(super) async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects WHERE merged_into IS NULL ORDER BY key"
        ))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(project_from)
        .collect()
    }

    pub(super) async fn project_activity(&self) -> StoreResult<Vec<ProjectActivity>> {
        let rows = sqlx::query(
            "SELECT p.id, p.display_name, p.key,
                    NULLIF(GREATEST(
                        COALESCE((SELECT MAX(t.created_at) FROM tasks t
                                   WHERE t.scope_id = axl_current_scope()
                                     AND t.project_id = p.id), '-infinity'::timestamptz),
                        COALESCE((SELECT MAX(t.updated_at) FROM tasks t
                                   WHERE t.scope_id = axl_current_scope()
                                     AND t.project_id = p.id), '-infinity'::timestamptz),
                        COALESCE((SELECT MAX(m.created_at) FROM messages m
                                   WHERE m.scope_id = axl_current_scope()
                                     AND m.project_id = p.id), '-infinity'::timestamptz),
                        COALESCE((SELECT MAX(pr.checked_at) FROM task_prs pr
                                   WHERE pr.scope_id = axl_current_scope()
                                     AND pr.project_id = p.id AND pr.checked_at IS NOT NULL),
                                 '-infinity'::timestamptz)
                    ), '-infinity'::timestamptz) AS latest_at
             FROM projects p
             WHERE p.scope_id = axl_current_scope() AND p.merged_into IS NULL
             ORDER BY latest_at DESC NULLS LAST, p.display_name, p.key",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(ProjectActivity {
                    project_id: row.try_get::<Uuid, _>("id")?.into(),
                    project_name: row.try_get("display_name")?,
                    project_key: row.try_get("key")?,
                    latest_at: row.try_get("latest_at")?,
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
        if let Some(p) = self.find_local_project(host, folder).await? {
            return Ok(p);
        }
        let adopted: Option<Uuid> = sqlx::query_scalar(
            "SELECT project_id FROM project_aliases WHERE local_host = $1 AND local_folder = $2
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(host)
        .bind(folder)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        if let Some(id) = adopted {
            return self
                .get_project(id.into())
                .await?
                .ok_or(StoreError::NotFound("project"));
        }
        // The plain key first; if another project has it, the folder-suffixed one, then numbered
        // ones (`local_key_candidates`). Either
        // insert may lose a race to the same folder, which the lookup below then finds.
        for candidate in crate::store::local_key_candidates(key, folder) {
            let mut tx = self.db.write().await?;
            sqlx::query(
                "INSERT INTO projects (id, key, display_name, created_at, local_host, local_folder)
                 VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING",
            )
            .bind(ProjectId::new().as_uuid())
            .bind(&candidate)
            .bind(display_name)
            .bind(now)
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
        // As SQLite's: the live local project, else a still-local one an alias points at.
        sqlx::query(concat!(
            "SELECT ",
            project_cols!(),
            " FROM projects
             WHERE id = COALESCE(
                 (SELECT p.id FROM projects p
                   WHERE p.local_host = $1 AND p.local_folder = $2 AND p.merged_into IS NULL),
                 (SELECT a.project_id FROM project_aliases a
                    JOIN projects p ON p.id = a.project_id
                   WHERE a.local_host = $1 AND a.local_folder = $2
                     AND p.merged_into IS NULL AND p.local_folder IS NOT NULL
                   ORDER BY a.created_at DESC, a.id DESC LIMIT 1))"
        ))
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
        // The project `local_project` would find for (host, folder), in its order: the live
        // local project, else the newest alias to a still-local project, else the newest
        // alias of any kind (an adoption's). A session of any token of the machine counts
        // (a re-login's older tokens still run bridges).
        let mut c = self.db.read().await?;
        let family = super::hosts::machine_family(&mut c, token).await?;
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM sessions s JOIN agents g ON g.id = s.agent_id
                  WHERE s.token_id = ANY($3)
                    AND g.project_id = COALESCE(
                        (SELECT p.id FROM projects p
                          WHERE p.local_host = $1 AND p.local_folder = $2
                            AND p.merged_into IS NULL),
                        (SELECT x.project_id FROM project_aliases x
                           JOIN projects p ON p.id = x.project_id
                          WHERE x.local_host = $1 AND x.local_folder = $2
                            AND p.merged_into IS NULL AND p.local_folder IS NOT NULL
                          ORDER BY x.created_at DESC, x.id DESC LIMIT 1),
                        (SELECT x.project_id FROM project_aliases x
                          WHERE x.local_host = $1 AND x.local_folder = $2
                          ORDER BY x.created_at DESC, x.id DESC LIMIT 1)))",
        )
        .bind(host)
        .bind(folder)
        .bind(family)
        .fetch_one(&mut *c)
        .await?)
    }

    pub(super) async fn note_adoption(&self, id: ProjectId, key: &str) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE projects SET adopt_key = $1
             WHERE id = $2 AND local_folder IS NOT NULL AND key <> $1
               AND adopt_key IS DISTINCT FROM $1",
        )
        .bind(key)
        .bind(id.as_uuid())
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
        let src = id.as_uuid();
        // Exclusive: no write is mid-transaction, none starts until this commits (the rule
        // at `merge_project`); then the task lock order, as it moves many task rows.
        let mut tx = self.db.write().await?;
        scope_lock(&mut tx, MERGE_LOCK).await?;
        task_lock(&mut tx).await?;
        let row = sqlx::query(
            "SELECT key, local_host, local_folder, adopt_key FROM projects
             WHERE id = $1 AND merged_into IS NULL AND local_folder IS NOT NULL
               AND adopt_key IS NOT NULL
             FOR UPDATE",
        )
        .bind(src)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("project"))?;
        let local = LocalRow::from(&row)?;
        let new_key: String = row.try_get("adopt_key")?;
        let target: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM projects WHERE key = $1 AND merged_into IS NULL AND id <> $2",
        )
        .bind(&new_key)
        .bind(src)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(dst) = target else {
            record_local_alias(&mut tx, &local, src, now).await?;
            sqlx::query(
                "UPDATE projects SET key = $1, display_name = $2, local_host = NULL,
                        local_folder = NULL, adopt_key = NULL
                 WHERE id = $3",
            )
            .bind(&new_key)
            .bind(display_name)
            .bind(src)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            let p = self
                .get_project(id)
                .await?
                .ok_or(StoreError::NotFound("project"))?;
            return Ok(Adoption::Renamed(p));
        };
        fold_local(&mut tx, src, &local, dst, now).await?;
        tx.commit().await?;
        let p = self
            .get_project(dst.into())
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
        let (src, dst) = (id.as_uuid(), target.as_uuid());
        // The locks an adoption takes, in its order; then both rows `FOR UPDATE`, so of two
        // racing moves (or a move and an adoption) the second finds the source retired.
        // Row-level security keeps both reads to this scope.
        let mut tx = self.db.write().await?;
        scope_lock(&mut tx, MERGE_LOCK).await?;
        task_lock(&mut tx).await?;
        let row = sqlx::query(
            "SELECT key, local_host, local_folder FROM projects
             WHERE id = $1 AND merged_into IS NULL AND local_host IS NOT NULL
             FOR UPDATE",
        )
        .bind(src)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::NotFound("project"))?;
        let local = LocalRow::from(&row)?;
        let live: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM projects
              WHERE id = $1 AND id <> $2 AND merged_into IS NULL
                AND local_host IS NULL AND local_folder IS NULL
              FOR UPDATE",
        )
        .bind(dst)
        .bind(src)
        .fetch_optional(&mut *tx)
        .await?;
        if live.is_none() {
            return Err(StoreError::NotFound("target project"));
        }
        fold_local(&mut tx, src, &local, dst, now).await?;
        tx.commit().await?;
        self.get_project(target)
            .await?
            .ok_or(StoreError::NotFound("target project"))
    }

    pub(super) async fn sync_forge_repos(
        &self,
        sync: ForgeRepoSync<'_>,
    ) -> StoreResult<ForgeRepoSyncOutcome> {
        let mut out = ForgeRepoSyncOutcome::default();
        for chunk in sync.repos.chunks(FORGE_SYNC_CHUNK) {
            let mut tx = self.db.write().await?;
            for repo in chunk {
                if is_local_key(&repo.key) {
                    out.skipped_local += 1;
                    continue;
                }
                sync_forge_repo(&mut tx, &sync, repo, &mut out).await?;
            }
            tx.commit().await?;
        }
        if sync.complete {
            let mut tx = self.db.write().await?;
            let gone = sqlx::query(
                "UPDATE project_forge_repos SET visible = false, gone_at = $4
                  WHERE forge = $1 AND host = $2 AND account_external_id = $3
                    AND visible AND last_seen_at < $5",
            )
            .bind(sync.forge)
            .bind(sync.host)
            .bind(sync.account_external_id)
            .bind(sync.now)
            .bind(sync.run_started)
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
        // A merged project's id names the project it was merged into, as `get_project`.
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE projects
                SET hidden_at = CASE WHEN $2 THEN COALESCE(hidden_at, $3) END
              WHERE id = COALESCE((SELECT merged_into FROM projects WHERE id = $1), $1)",
        )
        .bind(id.as_uuid())
        .bind(hidden)
        .bind(now)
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
        // A merged project's id names its survivor, as `get_project`.
        let rows = sqlx::query(
            "SELECT f.project_id, f.forge, f.host, f.account_external_id, a.account_login,
                    a.account_kind, f.repo_id, f.full_name, f.visible, f.archived_upstream,
                    f.first_seen_at, f.last_seen_at, f.gone_at
               FROM project_forge_repos f
               LEFT JOIN forge_accounts a
                 ON a.scope_id = f.scope_id AND a.forge = f.forge AND a.host = f.host
                AND a.external_id = f.account_external_id
              WHERE $1::uuid IS NULL OR f.project_id = COALESCE((SELECT merged_into
                      FROM projects WHERE id = $1), $1)
              ORDER BY f.project_id, f.visible DESC, f.last_seen_at DESC, f.repo_id",
        )
        .bind(project.map(|p| p.as_uuid()))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(ProjectForgeLink {
                    project_id: row.try_get::<Uuid, _>("project_id")?.into(),
                    forge: row.try_get("forge")?,
                    host: row.try_get("host")?,
                    account_external_id: row.try_get("account_external_id")?,
                    account_login: row.try_get("account_login")?,
                    account_kind: row.try_get("account_kind")?,
                    repo_id: row.try_get("repo_id")?,
                    full_name: row.try_get("full_name")?,
                    visible: row.try_get("visible")?,
                    archived_upstream: row.try_get("archived_upstream")?,
                    first_seen_at: row.try_get("first_seen_at")?,
                    last_seen_at: row.try_get("last_seen_at")?,
                    gone_at: row.try_get("gone_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn rename_project(
        &self,
        id: ProjectId,
        display_name: &str,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query("UPDATE projects SET display_name = $1 WHERE id = $2")
            .bind(display_name)
            .bind(id.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound("project"));
        }
        Ok(())
    }
}
