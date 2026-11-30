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
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let listed = serde_json::to_string(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>())
            .expect("strings serialize");
        let mut tx = self.db.write().await?;
        let rows: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE sub(id) AS (
                 SELECT id FROM tasks
                  WHERE id IN (SELECT value FROM json_each(?1)) AND status = 'done'
                 UNION
                 SELECT t.id FROM tasks t JOIN sub ON t.parent_id = sub.id)
             UPDATE tasks SET acked_at = ?2
              WHERE id IN (SELECT id FROM sub) AND status = 'done' AND acked_at IS NULL
              RETURNING id",
        )
        .bind(listed)
        .bind(ts::enc(now))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter().map(|s| uuid_of(s)).collect()
    }
}
