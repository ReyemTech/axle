use super::SqliteStore;
use super::common::ts;
use crate::store::*;
use sqlx::Row;

impl SqliteStore {
    pub(super) async fn replace_plugin_installs(
        &self,
        report: &PluginInstallReport,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let now = ts::enc(report.now);
        let project = report.project_id.map(|p| p.to_string());
        let mut tx = self.db.write().await?;
        for repo in &report.repos {
            sqlx::query(
                "DELETE FROM plugin_installs WHERE scope_id = ?1 AND host = ?2 AND harness = ?3
                   AND (project_id IS NULL OR project_id = ?4) AND repo = ?5",
            )
            .bind(in_scope)
            .bind(&report.host)
            .bind(&report.harness)
            .bind(&project)
            .bind(repo)
            .execute(&mut *tx)
            .await?;
        }
        for r in &report.rows {
            sqlx::query(
                "INSERT INTO plugin_installs(scope_id,id,host,harness,project_id,repo,plugin,installed,
                   install_scope,version,git_commit_sha,auto_update,reported_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            )
            .bind(in_scope)
            .bind(uuid::Uuid::now_v7().to_string())
            .bind(&report.host)
            .bind(&report.harness)
            .bind(r.project_id.map(|p| p.to_string()))
            .bind(&r.repo)
            .bind(&r.plugin)
            .bind(r.installed)
            .bind(&r.install_scope)
            .bind(&r.version)
            .bind(&r.git_commit_sha)
            .bind(r.auto_update)
            .bind(&now)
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
               FROM plugin_installs WHERE scope_id = ?1
              ORDER BY host, harness, repo, plugin, (project_id IS NOT NULL), project_id",
        )
        .bind(self.db.scope())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(PluginInstall {
                    host: r.try_get("host")?,
                    harness: r.try_get("harness")?,
                    project_id: r
                        .try_get::<Option<&str>, _>("project_id")?
                        .map(super::common::uuid_of)
                        .transpose()?,
                    repo: r.try_get("repo")?,
                    plugin: r.try_get("plugin")?,
                    installed: r.try_get("installed")?,
                    install_scope: r.try_get("install_scope")?,
                    version: r.try_get("version")?,
                    git_commit_sha: r.try_get("git_commit_sha")?,
                    auto_update: r.try_get("auto_update")?,
                    reported_at: ts::dec(r.try_get("reported_at")?)?,
                })
            })
            .collect()
    }

    pub(super) async fn put_plugin_answer(&self, a: &PluginAnswer) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        // One statement on the `plugin_answers_key` unique index, as on Postgres.
        sqlx::query(
            "INSERT INTO plugin_answers(scope_id,id,host,harness,project_id,repo,plugin,answer,
               approved_commit,version,answered_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT (scope_id, host, harness, repo, plugin, COALESCE(project_id, ''))
             DO UPDATE SET answer = excluded.answer, approved_commit = excluded.approved_commit,
                           version = excluded.version, answered_at = excluded.answered_at",
        )
        .bind(self.db.scope())
        .bind(uuid::Uuid::now_v7().to_string())
        .bind(&a.host)
        .bind(&a.harness)
        .bind(a.project_id.map(|p| p.to_string()))
        .bind(&a.repo)
        .bind(&a.plugin)
        .bind(&a.answer)
        .bind(&a.approved_commit)
        .bind(&a.version)
        .bind(ts::enc(a.answered_at))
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
               FROM plugin_answers WHERE scope_id = ?1 AND host = ?2 AND harness = ?3
              ORDER BY answered_at DESC, repo, plugin, (project_id IS NOT NULL), project_id",
        )
        .bind(self.db.scope())
        .bind(host)
        .bind(harness)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(answer_row).collect()
    }

    pub(super) async fn list_plugin_answers(&self) -> StoreResult<Vec<PluginAnswer>> {
        let rows = sqlx::query(
            "SELECT host,harness,project_id,repo,plugin,answer,approved_commit,version,answered_at
               FROM plugin_answers WHERE scope_id = ?1
              ORDER BY host, harness, repo, plugin, (project_id IS NOT NULL), project_id",
        )
        .bind(self.db.scope())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(answer_row).collect()
    }

    pub(super) async fn delete_plugin_answer(&self, k: &PluginAnswerKey) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "DELETE FROM plugin_answers WHERE scope_id = ?1 AND host = ?2 AND harness = ?3
               AND repo = ?4 AND plugin = ?5 AND COALESCE(project_id, '') = COALESCE(?6, '')",
        )
        .bind(self.db.scope())
        .bind(&k.host)
        .bind(&k.harness)
        .bind(&k.repo)
        .bind(&k.plugin)
        .bind(k.project_id.map(|p| p.to_string()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }
}

fn answer_row(r: &sqlx::sqlite::SqliteRow) -> StoreResult<PluginAnswer> {
    Ok(PluginAnswer {
        host: r.try_get("host")?,
        harness: r.try_get("harness")?,
        project_id: r
            .try_get::<Option<&str>, _>("project_id")?
            .map(super::common::uuid_of)
            .transpose()?,
        repo: r.try_get("repo")?,
        plugin: r.try_get("plugin")?,
        answer: r.try_get("answer")?,
        approved_commit: r.try_get("approved_commit")?,
        version: r.try_get("version")?,
        answered_at: ts::dec(r.try_get("answered_at")?)?,
    })
}
