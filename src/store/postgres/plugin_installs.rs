use super::PostgresStore;
use crate::store::*;
use sqlx::Row;

/// The advisory-lock class of one machine's plugin install report (two-key form, apart from
/// every other class). Its holder takes no other advisory lock.
const PLUGIN_INSTALLS_LOCK_CLASS: i32 = 0x706c_6769; // "plgi"

impl PostgresStore {
    pub(super) async fn replace_plugin_installs(
        &self,
        report: &PluginInstallReport,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        // Two reports from one machine must not interleave their deletes and inserts.
        sqlx::query(
            "SELECT pg_advisory_xact_lock($1, hashtext(current_setting('axl.scope_id') || '/' || $2 || '/' || $3))",
        )
        .bind(PLUGIN_INSTALLS_LOCK_CLASS)
        .bind(&report.host)
        .bind(&report.harness)
        .execute(&mut *tx)
        .await?;
        for repo in &report.repos {
            sqlx::query(
                "DELETE FROM plugin_installs WHERE scope_id = axl_current_scope() AND host = $1
                   AND harness = $2 AND (project_id IS NULL OR project_id = $3) AND repo = $4",
            )
            .bind(&report.host)
            .bind(&report.harness)
            .bind(report.project_id)
            .bind(repo)
            .execute(&mut *tx)
            .await?;
        }
        for r in &report.rows {
            sqlx::query(
                "INSERT INTO plugin_installs(scope_id,id,host,harness,project_id,repo,plugin,installed,
                   install_scope,version,git_commit_sha,auto_update,reported_at)
                 VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
            )
            .bind(uuid::Uuid::now_v7())
            .bind(&report.host)
            .bind(&report.harness)
            .bind(r.project_id)
            .bind(&r.repo)
            .bind(&r.plugin)
            .bind(r.installed)
            .bind(&r.install_scope)
            .bind(&r.version)
            .bind(&r.git_commit_sha)
            .bind(r.auto_update)
            .bind(report.now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn list_plugin_installs(&self) -> StoreResult<Vec<PluginInstall>> {
        let rows = sqlx::query(
            "SELECT host,harness,project_id,repo,plugin,installed,install_scope,version,
                    git_commit_sha,auto_update,reported_at
               FROM plugin_installs WHERE scope_id = axl_current_scope()
              ORDER BY host, harness, repo, plugin, (project_id IS NOT NULL), project_id",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(PluginInstall {
                    host: r.try_get("host")?,
                    harness: r.try_get("harness")?,
                    project_id: r.try_get("project_id")?,
                    repo: r.try_get("repo")?,
                    plugin: r.try_get("plugin")?,
                    installed: r.try_get("installed")?,
                    install_scope: r.try_get("install_scope")?,
                    version: r.try_get("version")?,
                    git_commit_sha: r.try_get("git_commit_sha")?,
                    auto_update: r.try_get("auto_update")?,
                    reported_at: r.try_get("reported_at")?,
                })
            })
            .collect()
    }

    pub(super) async fn put_plugin_answer(&self, a: &PluginAnswer) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        // One statement on the `plugin_answers_key` unique index: concurrent answers about
        // the same plugin leave one row, the last one written.
        sqlx::query(
            "INSERT INTO plugin_answers(scope_id,id,host,harness,project_id,repo,plugin,answer,
               approved_commit,version,answered_at)
             VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
             ON CONFLICT (scope_id, host, harness, repo, plugin,
                          COALESCE(project_id, '00000000-0000-0000-0000-000000000000'::uuid))
             DO UPDATE SET answer = EXCLUDED.answer, approved_commit = EXCLUDED.approved_commit,
                           version = EXCLUDED.version, answered_at = EXCLUDED.answered_at",
        )
        .bind(uuid::Uuid::now_v7())
        .bind(&a.host)
        .bind(&a.harness)
        .bind(a.project_id)
        .bind(&a.repo)
        .bind(&a.plugin)
        .bind(&a.answer)
        .bind(&a.approved_commit)
        .bind(&a.version)
        .bind(a.answered_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn plugin_answers(
        &self,
        host: &str,
        harness: &str,
    ) -> StoreResult<Vec<PluginAnswer>> {
        let rows = sqlx::query(
            "SELECT host,harness,project_id,repo,plugin,answer,approved_commit,version,answered_at
               FROM plugin_answers WHERE scope_id = axl_current_scope() AND host = $1
                AND harness = $2
              ORDER BY answered_at DESC, repo, plugin, (project_id IS NOT NULL), project_id",
        )
        .bind(host)
        .bind(harness)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(answer_row).collect()
    }

    pub(super) async fn list_plugin_answers(&self) -> StoreResult<Vec<PluginAnswer>> {
        let rows = sqlx::query(
            "SELECT host,harness,project_id,repo,plugin,answer,approved_commit,version,answered_at
               FROM plugin_answers WHERE scope_id = axl_current_scope()
              ORDER BY host, harness, repo, plugin, (project_id IS NOT NULL), project_id",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(answer_row).collect()
    }

    pub(super) async fn delete_plugin_answer(&self, k: &PluginAnswerKey) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "DELETE FROM plugin_answers WHERE scope_id = axl_current_scope() AND host = $1
               AND harness = $2 AND repo = $3 AND plugin = $4
               AND project_id IS NOT DISTINCT FROM $5",
        )
        .bind(&k.host)
        .bind(&k.harness)
        .bind(&k.repo)
        .bind(&k.plugin)
        .bind(k.project_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }
}

fn answer_row(r: &sqlx::postgres::PgRow) -> StoreResult<PluginAnswer> {
    Ok(PluginAnswer {
        host: r.try_get("host")?,
        harness: r.try_get("harness")?,
        project_id: r.try_get("project_id")?,
        repo: r.try_get("repo")?,
        plugin: r.try_get("plugin")?,
        answer: r.try_get("answer")?,
        approved_commit: r.try_get("approved_commit")?,
        version: r.try_get("version")?,
        answered_at: r.try_get("answered_at")?,
    })
}
