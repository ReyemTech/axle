//! Picker searches (`store::options`).

use sqlx::Row;

use crate::store::{AgentMatch, OptionSearch, StoreResult, TaskMatch};

use super::SqliteStore;
use super::common::{agent_from, opt_ts, parse_text, ts, uuid_of};

impl SqliteStore {
    pub(super) async fn agent_options(
        &self,
        search: &OptionSearch,
    ) -> StoreResult<Vec<AgentMatch>> {
        let (contains, prefix) = search.patterns();
        sqlx::query(
            "SELECT a.id, a.project_id, a.host, a.harness, a.created_at,
                    (SELECT MAX(s.last_tool_call_at) FROM sessions s
                     WHERE s.scope_id = ?1 AND s.agent_id = a.id) AS last_active_at
             FROM agents a
             WHERE a.scope_id = ?1 AND a.merged_into IS NULL
               AND (?2 IS NULL OR a.project_id = ?2)
               AND (?3 IS NULL
                    OR a.harness || '@' || a.host LIKE ?3 ESCAPE '\\'
                    OR EXISTS (SELECT 1 FROM projects p
                               WHERE p.scope_id = ?1 AND p.id = a.project_id
                                 AND (p.display_name LIKE ?3 ESCAPE '\\'
                                      OR p.key LIKE ?3 ESCAPE '\\')))
             ORDER BY CASE WHEN ?4 IS NOT NULL
                            AND (a.harness || '@' || a.host LIKE ?4 ESCAPE '\\'
                                 OR a.host LIKE ?4 ESCAPE '\\') THEN 0 ELSE 1 END,
                      last_active_at IS NULL, last_active_at DESC, a.created_at DESC, a.id DESC
             LIMIT ?5",
        )
        .bind(self.db.scope())
        .bind(search.project.map(|p| p.to_string()))
        .bind(contains)
        .bind(prefix)
        .bind(i64::from(search.capped()))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(AgentMatch {
                agent: agent_from(row, "")?,
                last_active_at: opt_ts(row, "last_active_at")?,
            })
        })
        .collect()
    }

    pub(super) async fn task_options(&self, search: &OptionSearch) -> StoreResult<Vec<TaskMatch>> {
        let (contains, prefix) = search.patterns();
        sqlx::query(
            "SELECT id, project_id, title, status, updated_at FROM tasks
             WHERE scope_id = ?1
               AND (?2 IS NULL OR project_id = ?2
                    OR EXISTS (SELECT 1 FROM task_projects tp
                               WHERE tp.scope_id = ?1 AND tp.task_id = tasks.id
                                 AND tp.project_id = ?2))
               AND (?3 IS NULL OR title LIKE ?3 ESCAPE '\\'
                    OR (?5 IS NOT NULL AND lower(substr(id, -8)) LIKE ?5))
             ORDER BY CASE WHEN ?4 IS NOT NULL AND title LIKE ?4 ESCAPE '\\' THEN 0
                           WHEN ?5 IS NOT NULL AND lower(substr(id, -8)) LIKE ?5 THEN 0
                           ELSE 1 END,
                      updated_at DESC, id DESC
             LIMIT ?6",
        )
        .bind(self.db.scope())
        .bind(search.project.map(|p| p.to_string()))
        .bind(contains)
        .bind(prefix)
        .bind(search.short_prefix())
        .bind(i64::from(search.capped()))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(TaskMatch {
                id: uuid_of(row.try_get("id")?)?,
                project_id: uuid_of(row.try_get("project_id")?)?,
                title: row.try_get("title")?,
                status: parse_text(row.try_get("status")?)?,
                updated_at: ts::dec(row.try_get("updated_at")?)?,
            })
        })
        .collect()
    }
}
