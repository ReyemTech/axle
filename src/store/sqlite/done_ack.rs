//! Acknowledging done tasks (hiding them from the board).

use time::OffsetDateTime;

use crate::domain::TaskId;
use crate::store::StoreResult;

use super::SqliteStore;
use super::common::{ts, uuid_of};

impl SqliteStore {
    pub(super) async fn ack_done_tasks(
        &self,
        ids: &[TaskId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        let in_scope = self.db.scope();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let listed = serde_json::to_string(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
            .expect("strings serialize");
        let mut tx = self.db.write().await?;
        let rows: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE sub(id) AS (
                 SELECT id FROM tasks
                  WHERE scope_id = ?1 AND id IN (SELECT value FROM json_each(?2))
                    AND status = 'done'
                 UNION
                 SELECT t.id FROM tasks t JOIN sub ON t.parent_id = sub.id WHERE t.scope_id = ?1)
             UPDATE tasks SET acked_at = ?3
              WHERE scope_id = ?1 AND id IN (SELECT id FROM sub) AND status = 'done'
                AND acked_at IS NULL
              RETURNING id",
        )
        .bind(in_scope)
        .bind(listed)
        .bind(ts::enc(now))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter().map(|s| uuid_of(s)).collect()
    }
}
