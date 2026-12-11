//! Picker searches (`store::options`).

use sqlx::Row;
use uuid::Uuid;

use crate::store::{AgentMatch, OptionSearch, StoreResult, TaskMatch};

use super::PostgresStore;
use super::common::{agent_from, parse_text};

impl PostgresStore {
    pub(super) async fn agent_options(
        &self,
        search: &OptionSearch,
    ) -> StoreResult<Vec<AgentMatch>> {
        let (contains, prefix) = search.patterns();
        sqlx::query(
            "SELECT a.id, a.project_id, a.host, a.harness, a.created_at,
                    (SELECT MAX(s.last_tool_call_at) FROM sessions s
                     WHERE s.agent_id = a.id) AS last_active_at
             FROM agents a
             WHERE a.merged_into IS NULL
               AND ($1::uuid IS NULL OR a.project_id = $1)
               AND ($2::text IS NULL
                    OR a.harness || '@' || a.host ILIKE $2 ESCAPE '\\'
                    OR EXISTS (SELECT 1 FROM projects p
                               WHERE p.id = a.project_id
                                 AND (p.display_name ILIKE $2 ESCAPE '\\'
                                      OR p.key ILIKE $2 ESCAPE '\\')))
             ORDER BY CASE WHEN $3::text IS NOT NULL
                            AND (a.harness || '@' || a.host ILIKE $3 ESCAPE '\\'
                                 OR a.host ILIKE $3 ESCAPE '\\') THEN 0 ELSE 1 END,
                      last_active_at DESC NULLS LAST, a.created_at DESC, a.id DESC
             LIMIT $4",
        )
        .bind(search.project.map(|p| p.as_uuid()))
        .bind(contains)
        .bind(prefix)
        .bind(i64::from(search.capped()))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(AgentMatch {
                agent: agent_from(row, "")?,
                last_active_at: row.try_get("last_active_at")?,
            })
        })
        .collect()
    }

    pub(super) async fn task_options(&self, search: &OptionSearch) -> StoreResult<Vec<TaskMatch>> {
        let (contains, prefix) = search.patterns();
        sqlx::query(
            "SELECT id, project_id, title, status, updated_at FROM tasks
             WHERE ($1::uuid IS NULL OR project_id = $1
                    OR EXISTS (SELECT 1 FROM task_projects tp
                               WHERE tp.task_id = tasks.id AND tp.project_id = $1))
               AND ($2::text IS NULL OR title ILIKE $2 ESCAPE '\\'
                    OR ($4::text IS NOT NULL AND right(id::text, 8) LIKE $4))
             ORDER BY CASE WHEN $3::text IS NOT NULL AND title ILIKE $3 ESCAPE '\\' THEN 0
                           WHEN $4::text IS NOT NULL AND right(id::text, 8) LIKE $4 THEN 0
                           ELSE 1 END,
                      updated_at DESC, id DESC
             LIMIT $5",
        )
        .bind(search.project.map(|p| p.as_uuid()))
        .bind(contains)
        .bind(prefix)
        .bind(search.short_prefix())
        .bind(i64::from(search.capped()))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            Ok(TaskMatch {
                id: row.try_get::<Uuid, _>("id")?.into(),
                project_id: row.try_get::<Uuid, _>("project_id")?.into(),
                title: row.try_get("title")?,
                status: parse_text(row.try_get("status")?)?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .collect()
    }
}
