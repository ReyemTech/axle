//! Acknowledging done tasks (hiding them from the board).

use time::OffsetDateTime;

use crate::domain::TaskId;
use crate::store::StoreResult;

use super::PostgresStore;
use super::common::{begin, task_lock};

impl PostgresStore {
    pub(super) async fn ack_done_tasks(
        &self,
        ids: &[TaskId],
        now: OffsetDateTime,
    ) -> StoreResult<Vec<TaskId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let listed: Vec<uuid::Uuid> = ids.iter().map(|i| i.as_uuid()).collect();
        let mut tx = begin(&self.pool).await?;
        // The lock order (see `TASK_LOCK`): one statement, many rows.
        task_lock(&mut tx).await?;
        let rows: Vec<uuid::Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE sub(id) AS (
                 SELECT id FROM tasks WHERE id = ANY($1) AND status = 'done'
                 UNION
                 SELECT t.id FROM tasks t JOIN sub ON t.parent_id = sub.id)
             UPDATE tasks SET acked_at = $2
              WHERE id IN (SELECT id FROM sub) AND status = 'done' AND acked_at IS NULL
              RETURNING id",
        )
        .bind(listed)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows.into_iter().map(TaskId::from).collect())
    }
}
